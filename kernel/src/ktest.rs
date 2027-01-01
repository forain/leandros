//! Boot-time kernel self-tests for the lane-kfacil facilities.
//!
//! Off unless the kernel command line (Limine `cmdline:`) names them:
//!   `ktest=all` or `ktest=irqctx,sync,kthread,workqueue,hrtimer,atomicpool,kva,pci,msi,firmware`
//!   `ktest.fw=/path/to/file`   file for the firmware test (default: the
//!                              largest of a few known big files)
//! They run in a kernel thread started just before the scheduler, print
//! `[KTEST] <name> PASS|FAIL` per test and a `[KTEST] summary` line. The
//! `msi` test wants `-device edu` (and, for MSI-X, a second
//! `-device virtio-rng-pci,disable-legacy=on`); the `firmware` test waits
//! up to 120 s for userspace init to mount the real root.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use sched::hrtimer::{HrTimer, TimerMode};
use sched::ksync::{KCompletion, KMutex, KRwLock, KSemaphore, KSpinLock, KWaitQueue};
use sched::{irqctx, kthread};
use crate::pauses::{self, Look, Span};

const ALL: [&str; 12] = ["irqctx", "lockdep", "sync", "kthread", "workqueue", "hrtimer", "atomicpool", "kva", "pci", "msi", "firmware", "gpulock"];
/// Opt-in only (not in `all`): a timing report, not a pass/fail facility test.
const EXTRA: [&str; 34] = ["homewake", "bootsleep", "vheap", "mkwrite", "msrcall", "blkbatch", "blkfua", "blkreuse", "kstackguard", "kstackrace", "stackoverflow", "irqpanic", "ksyncsleep", "sleepstress", "memperf", "kmodwin", "kmodload", "kmodkapi", "spinfw", "kvmmem", "elcheck", "kvmswitch", "svmswitch", "pinrace", "kvalow", "kmodflush", "tlback", "lateflush", "pctrunc", "vmatable", "tlbpark", "tlbirepeat", "kvmgen", "userroot"];

/// UART only, never the framebuffer console: a console
/// print flushes the framebuffer through virtio-gpu, and a test thread
/// printing while another CPU initialises the GPU under `VIRTIO_GPU` would
/// make that CPU's own `[GPU]` diagnostics drain these lines into a flush
/// that needs the lock it holds (seen on x86_64 TCG during development).
///
/// A line goes out whole, under the console lock, through the PATIENT putc (process-context bound, 200 ms, own
/// latch), not `serial_debug`'s IRQ-context putc: that one waits 5 ms for the UART and then latches TX_WEDGED,
/// dropping every byte until the host reader catches up. A test thread prints a burst of lines ~1 ms apart, and the
/// QEMU chardev socket takes only ~280 bytes before the host reader must be scheduled, so on a loaded host the rest
/// of the run (up to and including `[KTEST] ... PASS`) vanished while the thread ran to completion (lane sleepwake:
/// the "kthread never wakes" stall of `ktest=kmodkapi`).
fn log(s: &str) { crate::console_test_line(s.as_bytes()); }
macro_rules! say { ($($a:tt)*) => { log(&format!("[KTEST] {}\n", format!($($a)*))) }; }

struct T { name: &'static str, fails: u32, skipped: bool }

impl T {
    fn new(name: &'static str) -> T { say!("{}: start", name); T { name, fails: 0, skipped: false } }
    fn check(&mut self, ok: bool, what: &str) {
        if ok { say!("{}: ok   {}", self.name, what); } else { self.fails += 1; say!("{}: FAIL {}", self.name, what); }
    }
    fn skip(&mut self, why: &str) { self.skipped = true; say!("{}: SKIP {}", self.name, why); }
}

fn now() -> u64 { sched::monotonic_ns() }

fn opt<'a>(cmd: &'a str, key: &str) -> Option<&'a str> {
    cmd.split_ascii_whitespace().find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

/// Start the self-test thread if `ktest=` is on the command line.
pub fn maybe_start() {
    let cmd = match crate::boot_cmdline() { Some(c) => c, None => return };
    let list = match opt(cmd, "ktest") { Some(l) => l, None => return };
    let mut names: Vec<&'static str> = Vec::new();
    for n in list.split(',') {
        if n == "all" { names.extend_from_slice(&ALL); continue; }
        if let Some(k) = ALL.iter().chain(EXTRA.iter()).find(|k| **k == n) { names.push(k); } else { say!("unknown test '{}'", n); }
    }
    let fw = opt(cmd, "ktest.fw").map(String::from);
    if kthread::spawn("ktest", move || run(names, fw)).is_none() {
        log("[KTEST] could not spawn the test thread\n");
    }
}

fn run(names: Vec<&'static str>, fw: Option<String>) {
    // Let boot settle (servers, userspace init) a little.
    kthread::msleep(200);
    let (mut pass, mut fail, mut skip) = (0, 0, 0);
    for n in names {
        let t = match n {
            "irqctx" => t_irqctx(),
            "kstackguard" => t_kstackguard(),
            "kstackrace" => t_kstackrace(),
            "vmatable" => t_vmatable(),
            "tlbpark" => t_tlbpark(),
            "tlbirepeat" => t_tlbirepeat(),
            "userroot" => t_userroot(),
            "stackoverflow" => t_stackoverflow(),
            "ksyncsleep" => t_ksyncsleep(),
            "lockdep" => t_lockdep(),
            "sync" => t_sync(),
            "kthread" => t_kthread(),
            "workqueue" => t_workqueue(),
            "hrtimer" => t_hrtimer(),
            "atomicpool" => t_atomicpool(),
            "kva" => t_kva(),
            "memperf" => t_memperf(),
            "kmodwin" => t_kmodwin(),
            "kmodload" => t_kmodload(),
            "kmodkapi" => t_kmodkapi(),
            "sleepstress" => t_sleepstress(),
            "bootsleep" => t_bootsleep(),
            "homewake" => t_homewake(),
            "pci" => t_pci(),
            "msi" => t_msi(),
            "firmware" => t_firmware(fw.as_deref()),
            #[cfg(any(feature = "drv-virtio-gpu", feature = "mod-virtio-gpu"))]
            "gpulock" => t_gpulock(),
            "kvmmem" => t_kvmmem(),
            "kvmgen" => t_kvmgen(),
            "mkwrite" => t_mkwrite(),
            "pctrunc" => t_pctrunc(),
            "lateflush" => t_lateflush(),
            "blkbatch" => t_blkbatch(),
            "blkfua" => t_blkfua(),
            "blkreuse" => t_blkreuse(),
            "pinrace" => t_pinrace(),
            "kvalow" => t_kvalow(),
            "vheap" => t_vheap(),
            "kmodflush" => t_kmodflush(),
            "tlback" => t_tlback(),
            "irqpanic" => t_irqpanic(),
            "spinfw" => t_spinfw(fw.as_deref()),
            "elcheck" => t_elcheck(),
            "msrcall" => t_msrcall(),
            "kvmswitch" => t_kvmswitch(),
            "svmswitch" => t_svmswitch(),
            _ => continue,
        };
        if t.skipped && t.fails == 0 { say!("{} SKIP", t.name); skip += 1; }
        else if t.fails == 0 { say!("{} PASS", t.name); pass += 1; }
        else { say!("{} FAIL ({} checks failed)", t.name, t.fails); fail += 1; }
    }
    say!("summary: {} pass, {} fail, {} skip; sleep-in-atomic detections {}", pass, fail, skip, irqctx::sleep_violations());
}

// ── kstackrace (lane kstackrace) ─────────────────────────────────────────────
/// `ktest=kstackrace`: 4 kthreads allocate guarded task stacks in lockstep so
/// the four 512 KiB slots of a fresh 2 MiB region are mapped concurrently
/// (all four first-map the same page-table node). Every stack is then written
/// end to end and checked for its canary; with a non-atomic `ensure_table`
/// the loser's PTEs vanish and the zeroing faults (kernel #PF / data abort).
fn t_kstackrace() -> T {
    const STEPS: usize = 192;
    const NT: usize = 4;
    let mut t = T::new("kstackrace");
    if !mm::kstack::ready() { t.skip("kstack region not ready"); return t; }
    let barrier = Arc::new(AtomicUsize::new(0));
    let bad = Arc::new(AtomicU64::new(0));
    let got = Arc::new(AtomicU64::new(0));
    let held: Arc<[AtomicUsize]> = (0..NT * STEPS).map(|_| AtomicUsize::new(0)).collect::<Vec<_>>().into();
    let mut ths = Vec::new();
    for i in 0..NT {
        let (barrier, bad, got, held) = (barrier.clone(), bad.clone(), got.clone(), held.clone());
        let th = kthread::spawn("ktest-kstackrace", move || {
            for step in 0..STEPS {
                // Lockstep: wait (bounded) until all NT threads reached this step.
                let target = (step + 1) * NT;
                barrier.fetch_add(1, Ordering::AcqRel);
                let t0 = now();
                while barrier.load(Ordering::Acquire) < target && now() - t0 < 5_000_000 {
                    core::hint::spin_loop();
                }
                match mm::kstack::alloc(mm::kstack::Kind::Task) {
                    Some(b) => {
                        // Touch every page: alloc already zeroed it, so a lost PTE faulted there.
                        let mut ok = unsafe { *(b as *const u64) } == mm::kstack::CANARY;
                        let mut a = b;
                        while a < b + mm::kstack::TASK_SIZE {
                            unsafe { (a as *mut u64).add(1).write_volatile(a as u64); }
                            ok &= unsafe { (a as *const u64).add(1).read_volatile() } == a as u64;
                            a += 4096;
                        }
                        if !ok { bad.fetch_add(1, Ordering::Relaxed); }
                        held[i * STEPS + step].store(b, Ordering::Relaxed);
                        got.fetch_add(1, Ordering::Relaxed);
                    }
                    None => {}
                }
            }
        });
        match th { Some(th) => ths.push(th), None => t.check(false, "spawn") }
    }
    for th in &ths { t.check(th.join_timeout(20_000_000_000), "join"); }
    for h in held.iter() {
        let b = h.load(Ordering::Relaxed);
        if b != 0 { mm::kstack::free(b); }
    }
    t.check(bad.load(Ordering::Relaxed) == 0, &format!("{} bad stacks of {}", bad.load(Ordering::Relaxed), got.load(Ordering::Relaxed)));
    t.check(got.load(Ordering::Relaxed) > (NT * STEPS / 2) as u64, "most allocations succeeded");
    say!("kstackrace: {} stacks allocated concurrently", got.load(Ordering::Relaxed));
    t
}

// ── vmatable ─────────────────────────────────────────────────────────────────
/// `ktest=vmatable`: random mmap, munmap, mprotect, mremap, store and fork on a scratch address space, compared with a
/// plain model of its pages: which are mapped, how, what they hold, where the first free range is; and the index, the
/// free slots and the resident count agree with the table after every step.
fn t_vmatable() -> T {
    use mm::vmm::{AddressSpace, MMAP_BASE};
    const PG: usize = 4096;
    const N: usize = 384; // pages of the window
    let mut t = T::new("vmatable");
    let root = unsafe { sched::arch_alloc_page_table_root() };
    if root == 0 { t.check(false, "page table root"); return t; }
    let Some(mut a) = AddressSpace::try_new(root) else { t.check(false, "address space"); return t; };
    // (protection, value of the first word) per page
    let mut m: Vec<Option<(u32, u64)>> = alloc::vec![None; N];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = |n: usize| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed >> 11) as usize % n };
    let flags = |p: u32| {
        use mm::paging::PageFlags as F;
        let mut f = F::PRESENT | F::USER;
        if p & 2 != 0 { f |= F::WRITABLE; }
        f
    };
    let (mut bad, mut most, mut forks, mut moves) = (0usize, 0usize, 0usize, 0usize);
    for step in 0..6000u64 {
        let at = rnd(N);
        let n = 1 + rnd(24.min(N - at));
        let va = MMAP_BASE + at * PG;
        let hole = m[at..at + n].iter().all(|p| p.is_none());
        let full = m[at..at + n].iter().all(|p| p.is_some());
        let prot = [1u32, 3, 3, 0][rnd(4)];
        match rnd(9) {
            0 | 1 | 2 => {
                let ok = a.map_lazy(va, n * PG, flags(prot), false);
                if ok != hole { bad += 1; }
                if ok { a.set_prot(va, prot); a.merge_anon(va, va + n * PG); for p in &mut m[at..at + n] { *p = Some((prot, 0)); } }
            }
            3 => {
                if !a.unmap_range(va, n * PG) { bad += 1; }
                for p in &mut m[at..at + n] { *p = None; }
            }
            4 | 5 => {
                // Says whether there was anything to change.
                if a.mprotect(va, n * PG, prot) != m[at..at + n].iter().any(|p| p.is_some()) { bad += 1; }
                a.merge_anon(va, va + n * PG);
                for p in m[at..at + n].iter_mut().flatten() { p.0 = prot; }
            }
            6 | 7 => for i in at..at + n {
                if let Some((3, v)) = &mut m[i] {
                    *v = step + 1;
                    if !a.write_user_buf(MMAP_BASE + i * PG, &(step + 1).to_le_bytes()) { bad += 1; }
                }
            },
            _ => {
                // Move a range that lies in one mapping to a hole.
                let to = rnd(N - n + 1);
                if full && a.find(va).is_some_and(|r| r.end >= va + n * PG) && m[to..to + n].iter().all(|p| p.is_none()) {
                    let d = MMAP_BASE + to * PG;
                    if a.mremap_move(va, n * PG, d, n * PG, false) != d as isize { bad += 1; }
                    else { for i in 0..n { m[to + i] = m[at + i].take(); } moves += 1; }
                }
            }
        }
        if step % 500 == 499 {
            let r = unsafe { sched::arch_alloc_page_table_root() };
            match if r != 0 { mm::cow::clone_as(&mut a, r) } else { None } {
                Some(c) => {
                    forks += 1;
                    if !c.table_consistent() || c.regions.iter().flatten().count() != a.regions.iter().flatten().count() { bad += 1; }
                    if step % 1000 == 999 { drop(core::mem::replace(&mut a, c)); } // go on with the child
                }
                None => t.check(false, "fork of the scratch space"),
            }
        }
        if !a.table_consistent() { bad += 1; }
        most = most.max(a.regions.iter().flatten().count());
        if step % 16 == 0 {
            for (i, p) in m.iter().enumerate() {
                let r = a.find(MMAP_BASE + i * PG);
                if r.map(|r| r.prot) != p.map(|p| p.0) { bad += 1; }
                // Pages nobody wrote have no frame; the others hold their value.
                if let Some((q, v)) = p { if *v != 0 && *q != 0 {
                    let mut b = [0u8; 8];
                    if !a.read_user_buf(MMAP_BASE + i * PG, &mut b) || u64::from_le_bytes(b) != *v { bad += 1; }
                } }
            }
            let run = (0..N).find(|&i| (0..n).all(|k| i + k >= N || m[i + k].is_none())).unwrap_or(N);
            if a.find_free_range(n * PG) != Some(MMAP_BASE + run * PG) { bad += 1; }
        }
        if bad != 0 { say!("vmatable: first difference at step {}", step); break; }
    }
    t.check(bad == 0, &format!("table, index and model agree ({} differences)", bad));
    t.check(most > 20 && forks == 12 && moves > 20, &format!("the run was not trivial ({} mappings at most, {} forks, {} moves)", most, forks, moves));
    // Pieces that become equal again are one mapping again.
    a.unmap_range(MMAP_BASE, N * PG);
    t.check(a.regions.iter().flatten().count() == 0 && a.table_consistent(), "all unmapped");
    let ok = a.map_lazy(MMAP_BASE, 64 * PG, flags(3), false);
    for i in 0..64 { a.write_user_buf(MMAP_BASE + i * PG, &(i as u64 + 1).to_le_bytes()); }
    for i in (0..64).step_by(2) { a.mprotect(MMAP_BASE + i * PG, PG, 1); }
    let cut = a.regions.iter().flatten().count();
    for i in (0..64).step_by(2) { let v = MMAP_BASE + i * PG; a.mprotect(v, PG, 3); a.merge_anon(v, v + PG); }
    let left = a.regions.iter().flatten().count();
    let same = (0..64).all(|i| { let mut b = [0u8; 8]; a.read_user_buf(MMAP_BASE + i * PG, &mut b) && u64::from_le_bytes(b) == i as u64 + 1 });
    t.check(ok && cut == 64 && left == 1 && same && a.table_consistent(), &format!("mprotect: {} pieces, {} after they are equal again, data kept: {}", cut, left, same));
    // Pages whose protection goes back and forth stay by themselves, but only the last few; the others are joined again.
    a.unmap_range(MMAP_BASE, N * PG);
    let ok = a.map_lazy(MMAP_BASE, 64 * PG, flags(3), false);
    let (mut most, mut kept) = (0, 0);
    for page in (1..64).step_by(2) {
        let v = MMAP_BASE + page * PG;
        for i in 0..8 {
            a.mprotect(v, PG, if i % 2 == 0 { 1 } else { 3 });
            let (alone, gone) = a.protect_again(v, v + PG);
            if alone { kept += 1; } else { a.merge_anon(v, v + PG); }
            if let Some((s, e)) = gone { a.merge_anon(s, e); }
        }
        most = most.max(a.regions.iter().flatten().count());
    }
    t.check(ok && kept == 32 * 5 && most <= 1 + 2 * 8 && a.unjoined(MMAP_BASE, MMAP_BASE + 64 * PG) && a.table_consistent(),
        &format!("one page back and forth: {} calls without a join, {} pieces at most", kept, most));
    a.merge_anon(MMAP_BASE, MMAP_BASE + 64 * PG);
    t.check(a.regions.iter().flatten().count() == 1, "and one mapping again when it is asked for");
    // More pieces than one hold joins: it takes several, and the table is right after each.
    a.unmap_range(MMAP_BASE, N * PG);
    const PIECES: usize = 2 * mm::vmm::WALK_BUDGET + 100;
    let ok = a.map_lazy(MMAP_BASE, PIECES * PG, flags(3), false);
    for i in (0..PIECES).step_by(2) { a.mprotect(MMAP_BASE + i * PG, PG, 1); }
    a.mprotect(MMAP_BASE, PIECES * PG, 3);
    let cut = a.regions.iter().flatten().count();
    let (mut holds, mut good, mut at) = (0, true, Some(MMAP_BASE));
    while let Some(v) = at {
        at = a.merge_anon_step(v, MMAP_BASE + PIECES * PG);
        holds += 1;
        good &= a.table_consistent() && holds < 10;
        if !good { break; }
    }
    let left = a.regions.iter().flatten().count();
    t.check(ok && cut == PIECES && left == 1 && good && holds == 3, &format!("{} equal pieces: {} left after {} holds", cut, left, holds));
    a.unmap_range(MMAP_BASE, PIECES * PG);
    drop(a);
    kept_tables(&mut t);
    t
}

/// The page tables that small unmaps leave (`AddressSpace::keeps_tables`): those of one 2 MiB block stay, no others.
fn kept_tables(t: &mut T) {
    use mm::vmm::{AddressSpace, MMAP_BASE};
    use mm::paging::PageFlags as F;
    const PG: usize = 4096;
    const BLOCK: usize = 1 << 21;
    let root = unsafe { sched::arch_alloc_page_table_root() };
    if root == 0 { t.check(false, "page table root"); return; }
    let Some(mut a) = AddressSpace::try_new(root) else { t.check(false, "address space"); return; };
    let tables = |a: &AddressSpace| {
        let (mut n, mut at) = (0, 0);
        while at != usize::MAX { let (k, next) = a.page_table_pages(at); n += k; at = next; }
        n
    };
    let map = |a: &mut AddressSpace, va: usize, pages: usize| a.map_lazy(va, pages * PG, F::PRESENT | F::USER | F::WRITABLE, false);
    let touch = |a: &mut AddressSpace, va: usize| a.write_user_buf(va, &1u64.to_le_bytes());
    // One round of map, touch, unmap; the tables that are left.
    let round = |a: &mut AddressSpace, va: usize| { let ok = map(a, va, 1) && touch(a, va) && a.unmap_range(va, PG); if ok { tables(a) } else { usize::MAX } };
    // Blocks of different directories, so that each has three tables of its own but for the shared top one.
    let (x, y) = (MMAP_BASE, MMAP_BASE + (1 << 30));
    let n = [round(&mut a, x), round(&mut a, x), round(&mut a, y), round(&mut a, x), round(&mut a, y), round(&mut a, y), round(&mut a, x)];
    t.check(n == [0, 3, 3, 3, 3, 3, 3], &format!("the tables of one block stay: {:?}", n));
    t.check(a.unmap_range(y, BLOCK) && tables(&a) == 0, "an unmap of the whole block takes them");

    // A window that moves on, once and twice in each block.
    let (mut once, mut twice) = (0, 0);
    for i in 0..1000 { once = once.max(round(&mut a, x + i * BLOCK)); }
    for i in 0..1000 { round(&mut a, x + i * BLOCK); twice = twice.max(round(&mut a, x + i * BLOCK)); }
    t.check(once <= 3 && twice <= 3, &format!("a moving window keeps {} and {} tables at most", once, twice));

    // Mappings that stay, untouched, beside the ones that go: their blocks keep no table either.
    a.unmap_range(x, 1000 * BLOCK);
    let mut ok = tables(&a) == 0;
    for i in 0..64 { let v = x + i * BLOCK; ok &= map(&mut a, v, 1) && map(&mut a, v + PG, 1) && touch(&mut a, v); }
    let full = tables(&a);
    for i in 0..64 { ok &= a.unmap_range(x + i * BLOCK, PG); }
    let left = tables(&a);
    t.check(ok && full == 66 && left <= 3, &format!("64 blocks with a mapping left in each: {} tables, {} after the touched pages went", full, left));
    // What a table still maps stays.
    let v = x + 70 * BLOCK;
    let ok = map(&mut a, v, 3) && touch(&mut a, v) && touch(&mut a, v + 2 * PG) && a.unmap_range(v, PG) && a.unmap_range(v + PG, PG);
    let mut b = [0u8; 8];
    t.check(ok && a.read_user_buf(v + 2 * PG, &mut b) && u64::from_le_bytes(b) == 1 && a.virt_to_phys(v + 2 * PG).is_some(), "a page beside the unmapped ones keeps its entry");

    // The last pages of the address space: nothing is there, and nothing overflows.
    let last = usize::MAX & !(PG - 1);
    t.check(a.unmap_range(last - PG, PG) && a.unmap_range(last - PG, PG) && a.unmap_range(last, PG) && a.table_consistent(), "an unmap at the top of the address space");
}

// ── tlbirepeat ───────────────────────────────────────────────────────────────
/// `ktest=tlbirepeat`: with the second TLBI + DSB on (`arch_aarch64::tlbi`), the tests that unmap and reuse kernel
/// addresses pass and no flush goes without it; switched off, none is issued.
#[cfg(target_arch = "aarch64")]
fn t_tlbirepeat() -> T {
    use arch_aarch64::tlbi;
    use mm::paging::tlbstat::FLUSHES;
    let mut t = T::new("tlbirepeat");
    if let Some(v) = crate::boot_cmdline().and_then(|c| opt(c, "a64.tlbirepeat")) {
        t.check(tlbi::active() == (v == "1"), "a64.tlbirepeat sets the state");
    }
    // A flush under way on another CPU may be counted on one side only.
    let slack = sched::active_cpu_count() as u64;
    let before = tlbi::test_set(tlbi::ON_COUNT);
    let subs: [fn() -> T; 5] = [t_kva, t_kmodwin, t_kmodflush, t_tlbpark, t_lateflush];
    let all = tlbi::repeats();
    for f in subs {
        let (r0, f0) = (tlbi::repeats(), FLUSHES.load(Ordering::Relaxed));
        let sub = f();
        let (fl, re) = (FLUSHES.load(Ordering::Relaxed) - f0, tlbi::repeats() - r0);
        t.check(sub.fails == 0 && !sub.skipped, &format!("{} with the repeat on", sub.name));
        // A test may make no flush at all: held-back flushes that another CPU already covered.
        t.check(re + slack >= fl, &format!("{}: {} flushes, {} repeats", sub.name, fl, re));
    }
    let all = tlbi::repeats() - all;
    t.check(all > slack, &format!("{} repeats in total", all));
    let _ = tlbi::test_set(tlbi::OFF);
    let r0 = tlbi::repeats();
    let va = t_tlbirepeat as *const () as usize;
    for _ in 0..1000 { unsafe { tlbi::range(va, 1); } }
    let re = tlbi::repeats() - r0;
    t.check(re <= slack, &format!("off: 1000 flushes, {} repeats", re));
    let _ = tlbi::test_set(before);
    t
}

#[cfg(not(target_arch = "aarch64"))]
fn t_tlbirepeat() -> T { let mut t = T::new("tlbirepeat"); t.skip("aarch64 only"); t }

// ── userroot ─────────────────────────────────────────────────────────────────
/// `ktest=userroot`: which user page tables a CPU walks (`arch_aarch64::userroot`). A CPU that left a task finds
/// nothing at a user address, whatever others do with the tables and whatever the options. Loading a root forgets what the
/// CPU cached of the tables before. With `a64.asid=1` every user leaf has nG, and only then; a kernel leaf never. If a CPU refuses that, the fallback is checked and a line says SKIP.
///
/// QEMU's own emulation (TCG) empties the whole TLB whenever the ASID in TTBR0 changes, and at every `tlbi aside1`. There the
/// 2000 loads pass with a missing or wrong flush by ASID too; only a CPU's own TLB (KVM, HVF, a board) can fail them.
#[cfg(target_arch = "aarch64")]
fn t_userroot() -> T {
    use arch_aarch64::userroot;
    use mm::paging::{self, PageFlags};
    use mm::vmm::AddressSpace;
    extern "C" { fn arch_alloc_page_table_root() -> usize; fn arch_set_page_table(root: usize); fn arch_load_kernel_page_table(); }
    const VA: usize = 0x10_0000_0000;
    const SECOND: u64 = 1_000_000_000;
    /// The page a user access to `VA` would reach on this CPU, None: a fault.
    fn walk() -> Option<usize> {
        let par: u64;
        unsafe { core::arch::asm!("at s1e0r, {v}", "isb", "mrs {p}, par_el1", v = in(reg) VA, p = out(reg) par, options(nostack)); }
        if par & 1 != 0 { None } else { Some((par & 0x0000_FFFF_FFFF_F000) as usize) }
    }
    /// Reads `VA` as user space would. Only while it is mapped.
    fn peek() -> u64 {
        let v: u64;
        unsafe { core::arch::asm!("ldtr {v}, [{a}]", v = out(reg) v, a = in(reg) VA, options(nostack, readonly)); }
        v
    }
    /// The level 3 entry of `VA`; all tables exist.
    unsafe fn slot(root: usize) -> *mut u64 {
        let mut t = mm::phys_to_virt(root) as *mut u64;
        for sh in [39usize, 30, 21] { t = mm::phys_to_virt((t.add((VA >> sh) & 0x1FF).read() & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64; }
        t.add((VA >> 12) & 0x1FF)
    }
    fn move_to(cpu: usize) -> bool {
        let _ = sched::cred::sched_setaffinity(0, Some(1 << cpu));
        for _ in 0..500 { if unsafe { sched::cpu_id() } as usize == cpu { return true; } kthread::msleep(2); }
        false
    }
    /// Kernel threads run with interrupts masked, so this CPU keeps the root it has.
    fn wait_for(step: &AtomicU32, v: u32) -> bool {
        let t0 = now();
        while step.load(Ordering::Acquire) != v { if now() - t0 > 2 * SECOND { return false; } paging::tlb_service_pending(); core::hint::spin_loop(); }
        true
    }

    let mut t = T::new("userroot");
    let wants = crate::boot_cmdline().map_or(false, |c| opt(c, "a64.asid") == Some("1"));
    let mode = userroot::mode();
    if wants && mode == userroot::ASID_REFUSED { say!("userroot: SKIP the part with a64.asid=1: a CPU refuses it, see [MMU] above"); }
    else { t.check((mode == userroot::ASID) == wants, &format!("the kernel is in mode {}", mode)); }
    // Without the option on the command line either value is right.
    if let (false, Some(v @ ("0" | "1"))) = (wants, crate::boot_cmdline().and_then(|c| opt(c, "a64.zeroroot"))) {
        t.check(userroot::alone() == (v == "1"), &format!("a64.zeroroot={}, returns to user space {} write the root", v, if userroot::alone() { "never" } else { "may" }));
    }

    // Every CPU, the later started ones too: a kernel thread after whatever ran there.
    for cpu in 0..sched::active_cpu_count() {
        let seen = Arc::new(AtomicU32::new(0));
        let s = seen.clone();
        let th = kthread::spawn("ktest-root", move || {
            if !move_to(cpu) { return; }
            for _ in 0..20 { if userroot::detached() { s.fetch_add(1, Ordering::AcqRel); } kthread::msleep(2); }
        });
        let ended = th.map_or(false, |th| th.join_timeout(5 * SECOND));
        let n = seen.load(Ordering::Acquire);
        t.check(ended && n == 20, &format!("CPU {}: {} of 20 looks from a kernel thread on the zero root", cpu, n));
    }

    let root = unsafe { arch_alloc_page_table_root() };
    if root == 0 { t.check(false, "a page table root"); return t; }
    let space = AddressSpace::new(root);
    let (Some(fa), Some(fb)) = (mm::buddy::alloc(0), mm::buddy::alloc(0)) else { t.check(false, "two pages"); return t; };
    unsafe {
        (mm::phys_to_virt(fa) as *mut u64).write_volatile(0xA);
        (mm::phys_to_virt(fb) as *mut u64).write_volatile(0xB);
    }
    let flags = PageFlags::PRESENT | PageFlags::USER;
    if !unsafe { paging::map_page(root, VA, fa, flags) } { t.check(false, "map a page"); return t; }

    // This CPU leaves the tables, then another one changes them.
    if sched::active_cpu_count() < 2 { say!("userroot: one CPU, nobody else to change the tables"); } else {
        let step = Arc::new(AtomicU32::new(0));
        let s = step.clone();
        let th = kthread::spawn("ktest-unmap", move || {
            if !move_to(1) { return; }
            s.store(1, Ordering::Release);
            if !wait_for(&s, 2) { return; }
            unsafe { paging::unmap_page(root, VA); }
            // Leaving does not flush: CPU 0 may still have the old entry. After this it can only find a page by walking the tables.
            paging::tlb_flush_range(root, VA, 1);
            if unsafe { paging::map_page(root, VA, fb, flags) } { s.store(3, Ordering::Release); }
        });
        let there = move_to(0) && (0..1000).any(|_| { kthread::msleep(2); step.load(Ordering::Acquire) == 1 });
        let (mut on_a, mut left, mut changed) = (None, None, false);
        if there {
            unsafe { arch_set_page_table(root); }
            on_a = walk();
            unsafe { arch_load_kernel_page_table(); }
            step.store(2, Ordering::Release);
            changed = wait_for(&step, 3);
            left = walk();
        }
        let ended = th.map_or(false, |th| th.join_timeout(5 * SECOND));
        t.check(there && changed && ended, "a CPU changes tables that another one has left");
        t.check(on_a == Some(fa), &format!("the loaded tables are walked ({:x?})", on_a));
        t.check(left.is_none(), &format!("after leaving them nothing is there ({:x?})", left));
        if !ended { core::mem::forget(space); return t; } // it may still use the tables
    }

    // One CPU, two contents of one address in turn, and no flush but that of the load.
    let mut wrong = 0;
    unsafe {
        let leaf = slot(root);
        let bits = leaf.read() & !0x0000_FFFF_FFFF_F000;
        for i in 0..2000 {
            let (frame, want) = if i & 1 == 0 { (fa, 0xA) } else { (fb, 0xB) };
            leaf.write_volatile(frame as u64 | bits);
            core::arch::asm!("dsb ishst", "isb", options(nostack));
            arch_set_page_table(root);
            if peek() != want { wrong += 1; }
            arch_load_kernel_page_table();
            leaf.write_volatile(0);
            core::arch::asm!("dsb ishst", "isb", options(nostack));
        }
        paging::tlb_flush_range(root, VA, 1);
    }
    t.check(wrong == 0, &format!("2000 loads after a change of the tables: {} stale reads", wrong));

    // nG, by each of the three ways to map.
    let ng = userroot::ng();
    // If only a later CPU refused, the leaves keep nG.
    t.check(ng == wants || mode == userroot::ASID_REFUSED, &format!("user leaves {} global", if ng { "are not" } else { "are" }));
    const NG: u64 = 1 << 11;
    const RUN: usize = VA + 0x20_0000 - 0x1000; // over the end of a leaf table
    const BLOCK: usize = VA + 0x60_0000 - 0x1000;
    let frames = [fa, fb];
    let made = unsafe {
        paging::map_page(root, VA, fa, flags) && paging::map_run(root, RUN, &frames, flags) == 2 && paging::map_block(root, BLOCK, fa, 2, flags) == 2
    };
    let leaves = [VA, RUN, RUN + 0x1000, BLOCK, BLOCK + 0x1000].map(|v| paging::leaf_pte(root, v));
    t.check(made && leaves.iter().all(|&e| e & 1 != 0 && (e & NG != 0) == ng), &format!("map_page, map_run and map_block: {:x?}", leaves));
    unsafe { for v in [VA, RUN, RUN + 0x1000, BLOCK, BLOCK + 0x1000] { paging::unmap_page(root, v); } }
    paging::tlb_flush_as(root);
    // The kernel's: one of this stack, and one that is mapped now.
    let mark = 0u64;
    let kernel_leaf = |va: usize| paging::leaf_pte(paging::get_kernel_root(), va);
    let stack = kernel_leaf(core::ptr::addr_of!(mark) as usize);
    let mapped = mm::buddy::alloc(0).map_or(0, |f| match mm::kva::vmap(&[f as u64], mm::kva::CacheMode::WriteBack) {
        Some(va) => { let e = kernel_leaf(va); mm::kva::unmap_and_free(va, &[(f, 0)]); e }
        None => { mm::buddy::free(f, 0); 0 }
    });
    t.check([stack, mapped].iter().all(|&e| e & 1 != 0 && e & NG == 0), &format!("kernel leaves are global: stack {:x}, vmap {:x}", stack, mapped));

    // The registers: the ASID of a loaded root, and where the CPU takes it from.
    let (tcr, ttbr0): (u64, u64);
    unsafe {
        arch_set_page_table(root);
        core::arch::asm!("mrs {}, tcr_el1", "mrs {}, ttbr0_el1", out(reg) tcr, out(reg) ttbr0, options(nomem, nostack));
        arch_load_kernel_page_table();
    }
    t.check(ttbr0 & 0x0000_FFFF_FFFF_F000 == root as u64 && ttbr0 >> 48 == userroot::by_asid() as u64 && ttbr0 & 1 == 0, &format!("TTBR0 of a loaded root {:x}", ttbr0));
    t.check(!ng || tcr & (1 << 22 | 1 << 36) == 0, &format!("TCR.A1 and TCR.AS ({:x})", tcr));
    let _ = sched::cred::sched_setaffinity(0, Some(u64::MAX));
    drop(space);
    mm::buddy::free(fa, 0);
    mm::buddy::free(fb, 0);
    t
}

#[cfg(not(target_arch = "aarch64"))]
fn t_userroot() -> T { let mut t = T::new("userroot"); t.skip("aarch64 only"); t }

// ── tlbpark ──────────────────────────────────────────────────────────────────
/// `ktest=tlbpark`: freed kernel stacks whose TLB flush is not acknowledged (here: every ticket is held) stay in the
/// table where every CPU finds them, also while another CPU waits for them; the table is bounded; none of their frames
/// is handed out before; and all come back when the flushes complete.
fn t_tlbpark() -> T {
    use mm::kstack::{self, Kind};
    let mut t = T::new("tlbpark");
    if !kstack::ready() { t.skip("kstack region not ready"); return t; }
    let batches = kstack::max_batches();
    // Enough to fill the table and leave a rest for the cache.
    let n = batches * 32 + 160;
    let mut held = Vec::new();
    for _ in 0..n { match kstack::alloc(Kind::Task) { Some(b) => held.push(b), None => break } }
    t.check(held.len() == n, &format!("{} of {} stacks allocated", held.len(), n));
    kstack::drain(true);
    kstack::set_hold_parked(true);
    for b in held.drain(..) { kstack::free(b); }
    let (nb, ns, nc) = (kstack::parked_batches(), kstack::parked(), kstack::cached());
    say!("tlbpark: {} batches {} stacks parked, {} cached (table {})", nb, ns, nc, batches);
    t.check(nb == batches && ns == batches * 32, "table full, not beyond its bound");
    t.check(nc >= 64, "the rest stays in the cache");

    // A CPU that waits for the batches must not hide them from this one.
    let (stop, rounds) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (s2, r2) = (stop.clone(), rounds.clone());
    let th = kthread::spawn("ktest-tlbpark", move || {
        while !s2.load(Ordering::Acquire) { mm::kstack::drain(true); r2.fetch_add(1, Ordering::Relaxed); kthread::cond_resched(); }
    });
    t.check(th.is_some(), "spawn");
    let mut w = 0;
    while rounds.load(Ordering::Relaxed) == 0 && w < 500 { kthread::msleep(2); w += 1; }
    let (t0, mut looks, mut hidden) = (now(), 0u64, 0u64);
    while now() - t0 < 300_000_000 {
        looks += 1;
        if kstack::parked_batches() != batches { hidden += 1; }
        if looks % 64 == 0 { kthread::cond_resched(); }
    }
    t.check(hidden == 0, &format!("parked batches visible all the time ({} of {} looks missed them)", hidden, looks));

    let mut got = Vec::new();
    for _ in 0..256 { match mm::buddy::alloc(5) { Some(p) => got.push(p), None => break } }
    let reused = got.iter().filter(|&&p| kstack::is_parked_frame(p)).count();
    t.check(reused == 0, &format!("no frame of a parked stack handed out ({} of {})", reused, got.len()));
    for p in got { mm::buddy::free(p, 5); }
    // A new stack comes from the cache, not from the table.
    let b = kstack::alloc(Kind::Task);
    t.check(b.is_some() && kstack::parked() == batches * 32, "stacks are still allocated while the table is full");
    if let Some(b) = b { kstack::free(b); }

    stop.store(true, Ordering::Release);
    if let Some(th) = th { t.check(th.join_timeout(5_000_000_000), "waiter ends"); }
    let free0 = mm::buddy::free_pages();
    kstack::set_hold_parked(false);
    // Each free of a stack unmaps one batch while the cache is too long.
    for _ in 0..1000 {
        kstack::drain(true);
        if kstack::parked() == 0 && kstack::cached() < 64 { break; }
        if let Some(b) = kstack::alloc(Kind::Task) { kstack::free(b); }
    }
    t.check(kstack::parked() == 0 && kstack::cached() < 64, &format!("all came back: {} parked, {} cached", kstack::parked(), kstack::cached()));
    let freed = mm::buddy::free_pages().saturating_sub(free0);
    t.check(freed >= batches * 32 * 32 * 3 / 4, &format!("{} pages free again", freed));
    t
}

// ── kstackguard / stackoverflow (lane stackguard) ───────────────────────────

/// `ktest=kstackguard`: the stack region is up, a task stack is mapped over
/// its whole length with nothing mapped just below it or just above its top
/// (the slot's gap), the boot stack's guard page is gone, and the depths are
/// printed. Opt-in (not in `all`).
fn t_kstackguard() -> T {
    let mut t = T::new("kstackguard");
    let root = mm::paging::get_kernel_root();
    t.check(mm::kstack::ready(), "kstack region ready");
    match mm::kstack::alloc(mm::kstack::Kind::Task) {
        Some(b) => {
            let size = mm::kstack::TASK_SIZE;
            t.check(b % size == 0, "task stack aligned to its size");
            t.check(mm::paging::leaf_pte(root, b) != 0 && mm::paging::leaf_pte(root, b + size - 8) != 0, "stack mapped");
            t.check(mm::paging::leaf_pte(root, b - 4096) == 0, "page below the stack unmapped");
            t.check(mm::paging::leaf_pte(root, b - 128 * 1024) == 0, "slot's lower half unmapped");
            t.check(unsafe { *(b as *const u64) } == mm::kstack::CANARY, "canary armed");
            t.check(mm::kstack::describe(b - 8) == Some("task"), "describe() names an overflow below it");
            mm::kstack::free(b);
        }
        None => t.check(false, "alloc a task stack"),
    }
    // Page tables of slots that are all free go back, and come back with their guards.
    let late = || mm::paging::tlbstat::TIMEOUTS.load(Ordering::Relaxed);
    let late0 = late();
    let (tf0, own0) = (mm::kstack::tables_freed(), kstack_pages());
    for round in 0..4 {
        // Rounds 2 and 3: no contiguous block for a stack.
        mm::kstack::set_no_blocks(round >= 2);
        let s0 = mm::kstack::scattered();
        let held = kstack_churn(&mut t);
        let made = mm::kstack::scattered() - s0;
        t.check(if round < 2 { made == 0 } else { made >= 800 }, &format!("round {}: {} stacks made of single pages", round, made));
        let ok = held.iter().all(|&b| {
            let size = mm::kstack::TASK_SIZE;
            for a in (b + 8..b + size).step_by(4096) { unsafe { (a as *mut usize).write_volatile(a); } }
            (b + 8..b + size).step_by(4096).all(|a| unsafe { (a as *const usize).read_volatile() } == a)
                && mm::paging::leaf_pte(root, b - 8) == 0 && mm::paging::leaf_pte(root, b + size) == 0
        });
        t.check(ok, &format!("round {}: {} stacks work, nothing is mapped below and above them", round, held.len()));
        for b in held { mm::kstack::free(b); }
        t.check(kstack_settle(), "ready for the next round");
    }
    // A CPU stack (256 KiB) made of single pages.
    let cpu = mm::kstack::alloc_cpu();
    t.check(cpu.map_or(false, |b| mm::kstack::in_region(b) && mm::paging::leaf_pte(root, b) != 0
        && mm::paging::leaf_pte(root, b + mm::kstack::CPU_SIZE - 8) != 0 && mm::paging::leaf_pte(root, b - 8) == 0),
        "a guarded CPU stack made of single pages");
    if let Some(b) = cpu { mm::kstack::free_cpu(b); }
    mm::kstack::set_no_blocks(false);
    let mut settled = kstack_settle();
    // Batches that wait for their flush at the same time leave tables of groups they emptied together; those go when the groups
    // are used and emptied again.
    let mut again = 0;
    while settled && mm::kstack::tables().1 > 4 && again < 8 {
        for b in kstack_churn(&mut t) { mm::kstack::free(b); }
        settled = kstack_settle();
        again += 1;
    }
    say!("kstackguard: {} flushes a CPU was late for, {} more rounds for the page tables", late() - late0, again);
    let (tf, lost) = (mm::kstack::tables_freed() - tf0, kstack_pages() - own0);
    // 800 stacks need 200 tables; at most 64 stacks stay cached.
    t.check(tf >= 4 * 100, &format!("page tables given back ({})", tf));
    // The cache keeps up to 64 stacks; the boot goes on beside this test, so some new tasks may be there too.
    t.check(lost <= 128 * 32, &format!("pages held by kernel stacks: {} more than before", lost));
    t.check(settled && mm::kstack::tables().1 <= 4, &format!("no stack parked, {:?} page tables (all, unused)", mm::kstack::tables()));
    let g = core::ptr::addr_of!(crate::EARLY_STACK) as usize;
    let boot_guarded = mm::paging::leaf_pte(root, g) == 0;
    say!("kstackguard: boot stack guard page {}", if boot_guarded { "unmapped" } else { "NOT unmapped (large-page image mapping)" });
    let mut s = String::new();
    mm::kstack::render(&mut s);
    for l in s.lines() { say!("kstackguard: {}", l); }
    t
}

/// Wait until no unmapped stack waits for its flush and the cache has its normal length; false after 10 s. One `drain` is not
/// enough: it gives up after one bounded wait (a few ms), and a CPU answers later than that when the host of a virtual machine
/// does not run it. The stacks stay allocated until it has answered.
fn kstack_settle() -> bool {
    use mm::kstack;
    let t0 = sched::monotonic_ns();
    loop {
        kstack::drain(true);
        if kstack::parked() == 0 {
            if kstack::cached() < 64 { return true; }
            // The cache grew while too many batches waited: each free unmaps one more.
            if let Some(b) = kstack::alloc(kstack::Kind::Task) { kstack::free(b); }
        }
        if sched::monotonic_ns() - t0 > 10_000_000_000 { return false; }
        kthread::msleep(2);
    }
}

/// Pages the stack allocator holds now, from the page allocator's own books.
fn kstack_pages() -> isize {
    let mut n = 0;
    mm::buddy::site_census(&mut |f, _, live, _| if f.ends_with("kstack.rs") { n += live; });
    n
}

/// 800 stacks made and freed, which leaves groups of slots without a page table; then 200 made again and returned.
fn kstack_churn(t: &mut T) -> Vec<usize> {
    let make = |n: usize| (0..n).filter_map(|_| mm::kstack::alloc(mm::kstack::Kind::Task)).collect::<Vec<_>>();
    let all = make(800);
    t.check(all.len() == 800, "800 task stacks");
    for b in all { mm::kstack::free(b); }
    // Else the 200 may all come from a cache that grew behind late flushes, and none is made.
    t.check(kstack_settle(), "the freed stacks are flushed and the cache is short again");
    make(200)
}

#[allow(unconditional_recursion)] // runs into the stack guard on purpose (ktest=stackoverflow)
#[inline(never)]
fn so_recurse(depth: usize) -> usize {
    let mut buf = [0u8; 1024];
    unsafe { core::ptr::write_volatile(&mut buf[0], depth as u8); }
    let r = so_recurse(depth + 1);
    core::hint::black_box(&buf);
    r + buf[0] as usize
}

/// `ktest=stackoverflow`: recurse on this kernel thread's stack until it hits
/// the guard. EXPECTED to end the boot with "[KERN] kernel stack overflow
/// cpu=N task=P sp=... (task stack guard)". Opt-in, deliberately fatal.
fn t_stackoverflow() -> T {
    let mut t = T::new("stackoverflow");
    say!("stackoverflow: recursing on a {} KiB kernel stack until the guard (the kernel should stop with a stack-overflow report)", sched::KERNEL_STACK_SIZE / 1024);
    // On a stack of single pages, in a group whose page table was given back and made again.
    mm::kstack::set_no_blocks(true);
    let tf0 = mm::kstack::tables_freed();
    let _held = kstack_churn(&mut t);
    say!("stackoverflow: {} page tables were given back before", mm::kstack::tables_freed() - tf0);
    let th = kthread::spawn("ktest-overflow", || { core::hint::black_box(so_recurse(0)); });
    if let Some(th) = th { th.join_timeout(20_000_000_000); }
    t.check(false, "returned from unbounded recursion (guard did not fire)");
    t
}

// ── elcheck (kvm-vhe) ───────────────────────────────────────────────────────

/// CurrentEL: EL1 in a default build (every entry path drops EL2 to EL1); EL2
/// with VHE (E2H=TGE=1) and the host tick on CNTHP (INTID 26) in a `drv-kvm`
/// build booted with `virtualization=on`. A `drv-kvm` build on a machine
/// without EL2 stays at EL1 and is checked as such. Not in `ktest=all`.
fn t_elcheck() -> T {
    let mut t = T::new("elcheck");
    #[cfg(not(target_arch = "aarch64"))]
    { t.skip("aarch64 only"); }
    #[cfg(target_arch = "aarch64")]
    {
        use arch_aarch64::hyp;
        let el = hyp::current_el();
        say!("elcheck: CurrentEL={} at_el2={} vhe={} hcr={:#x}", el, hyp::at_el2(), hyp::vhe(), hyp::host_hcr());
        t.check(el == 1 || el == 2, "CurrentEL is EL1 or EL2");
        t.check(hyp::at_el2() == (el == 2), "hyp::at_el2() agrees with CurrentEL");
        if cfg!(not(feature = "drv-kvm-host")) {
            t.check(el == 1, "default build (no drv-kvm-host) runs at EL1");
        } else if el == 2 {
            t.check(hyp::vhe(), "EL2 host has HCR_EL2.E2H set");
            t.check(hyp::host_hcr() & hyp::HCR_TGE != 0, "EL2 host has HCR_EL2.TGE set");
            t.check(arch_aarch64::gic::ppi_virt_timer() == 26, "host tick is CNTHP (INTID 26), not CNTV (27)");
        }
    }
    t
}

// ── msrcall (lane msrcall) ───────────────────────────────────────────────────

/// `ktest=msrcall`: read the TSC (MSR 0x10) on every CPU through the cross-CPU call (from a
/// kthread that migrates freely), refuse a non-allowlisted MSR, an absent CPU, and cross-check topology.
fn t_msrcall() -> T {
    let mut t = T::new("msrcall");
    #[cfg(not(target_arch = "x86_64"))]
    { t.skip("x86_64 only"); }
    #[cfg(target_arch = "x86_64")]
    {
        use crate::kmod::exports::{kapi_rdmsr_allowed, kapi_cpu_topo, kapi_cpu_count};
        let n = kapi_cpu_count() as i32;
        say!("msrcall: {} cpus", n);
        // Let the boot-time userspace burst settle: syscalls run with IF=0, so a CPU inside a long one cannot take the IPI.
        while now() < 5_000_000_000 { kthread::msleep(50); }
        t.check(n >= 1, "at least one cpu");
        let mut tsc = 0u64;
        for _round in 0..200 {
            for c in 0..n {
                tsc = 0;
                let r = kapi_rdmsr_allowed(c, 0x10, &mut tsc);
                if r != 0 || tsc == 0 { t.check(false, &alloc::format!("rdmsr 0x10 on cpu {} -> {} ({:#x})", c, r, tsc)); return t; }
            }
        }
        t.check(true, "TSC read on every cpu, 200 rounds");
        let mut a = 0u64; let mut b = 0u64;
        t.check(kapi_rdmsr_allowed(0, 0x10, &mut a) == 0 && kapi_rdmsr_allowed(n - 1, 0x10, &mut b) == 0, "first and last cpu read");
        t.check(kapi_rdmsr_allowed(-1, 0x10, &mut a) == 0, "package scope (-1) read");
        let mut v = 0u64;
        t.check(kapi_rdmsr_allowed(0, 0xC000_0080, &mut v) == -1, "EFER refused with -EPERM (cpu 0)");
        t.check(kapi_rdmsr_allowed(n - 1, 0x1B, &mut v) == -1, "APIC_BASE refused with -EPERM (remote)");
        t.check(kapi_rdmsr_allowed(n, 0x10, &mut v) == -19, "absent cpu -> -ENODEV");
        t.check(kapi_rdmsr_allowed(0, 0x10, core::ptr::null_mut()) == -22, "null out -> -EINVAL");
        t.check(crate::kmod::exports::kapi_wrmsr_allowed(0, 0xC000_0080, 0) == -1, "wrmsr EFER refused with -EPERM");
        t.check(crate::kmod::exports::kapi_wrmsr_allowed(0, 0x10, 0) == -1 && crate::kmod::exports::kapi_wrmsr_allowed(-1, 0x611, 0) == -1, "wrmsr TSC / RAPL energy refused (only the power limits are writable)");
        // An allowlisted MSR the machine may lack: ok or -EIO, never a hang or a crash.
        let r = kapi_rdmsr_allowed(n - 1, 0x611, &mut v);
        t.check(r == 0 || r == -5, "RAPL energy: value or -EIO");
        // Concurrent all-to-all: every CPU tags itself via TSC_AUX, then 4 threads call each other
        // 10k times each. No -EAGAIN under no load, and no answer from the wrong CPU.
        if n >= 2 {
            let stop = Arc::new(AtomicBool::new(false));
            let mut tag = Vec::new();
            for _ in 0..n {
                let stop = stop.clone();
                if let Some(h) = kthread::spawn("msrtag", move || {
                    let t0 = now();
                    while !stop.load(Ordering::Relaxed) && now() - t0 < 300_000_000 {
                        sched::preempt_disable();
                        let me = unsafe { arch_x86_64::smp::arch_cpu_id() } as u64;
                        arch_x86_64::cpufreq::wrmsr_safe(0xC000_0103, me);
                        sched::preempt_enable();
                        kthread::cond_resched();
                        core::hint::spin_loop();
                    }
                }) { tag.push(h); }
            }
            for h in &tag { h.join_timeout(5_000_000_000); }
            let (eagain, wrong, errs, done) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
            let mut ths = Vec::new();
            for w in 0..n.max(4) {
                let (eagain, wrong, errs, done) = (eagain.clone(), wrong.clone(), errs.clone(), done.clone());
                if let Some(h) = kthread::spawn("msrstress", move || {
                    for i in 0..10_000i32 {
                        let c = (w + 1 + i) % n;
                        let mut v = 0u64;
                        match kapi_rdmsr_allowed(c, 0xC000_0103, &mut v) {
                            0 => { if v != c as u64 { wrong.fetch_add(1, Ordering::Relaxed); } }
                            -11 => { eagain.fetch_add(1, Ordering::Relaxed); }
                            _ => { errs.fetch_add(1, Ordering::Relaxed); }
                        }
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                }) { ths.push(h); }
            }
            for h in &ths { t.check(h.join_timeout(60_000_000_000), "msrstress join"); }
            say!("msrcall: stress done={} eagain={} wrong={} errs={}", done.load(Ordering::Relaxed), eagain.load(Ordering::Relaxed), wrong.load(Ordering::Relaxed), errs.load(Ordering::Relaxed));
            t.check(wrong.load(Ordering::Relaxed) == 0, "no wrong-CPU answer");
            t.check(eagain.load(Ordering::Relaxed) == 0, "no -EAGAIN under no load");
            t.check(errs.load(Ordering::Relaxed) == 0, "no other errors");
        }
        let mut topo = [0u32; 4];
        t.check(kapi_cpu_topo(0, topo.as_mut_ptr()) == 0, "topology of cpu 0");
        say!("msrcall: cpu0 topo apic/smt/core/pkg = {:?}; last tsc {:#x}", topo, tsc);
        t.check(kapi_cpu_topo(n as u32, topo.as_mut_ptr()) == -19, "topology of absent cpu -> -ENODEV");
    }
    t
}

// ── kvmswitch (kvm-switch) ──────────────────────────────────────────────────

/// Enter a one-page guest (hand-built stage 2, IPA 0x4000_0000) that executes
/// `hvc #0`, and check the exit. Opt-in; needs a `drv-kvm` build running at EL2
/// with VHE (`virtualization=on`), otherwise SKIP. Written, not yet run.
fn t_kvmswitch() -> T {
    let mut t = T::new("kvmswitch");
    #[cfg(not(all(target_arch = "aarch64", feature = "drv-kvm")))]
    { t.skip("needs aarch64 + drv-kvm"); }
    #[cfg(all(target_arch = "aarch64", feature = "drv-kvm"))]
    {
        use arch_aarch64::kvm::{enter, VcpuHw};
        use arch_aarch64::hyp;
        if !hyp::vhe() { t.skip("not running at EL2 with VHE"); return t; }
        const IPA: u64 = 0x4000_0000;
        let pages: Vec<usize> = (0..4).filter_map(|_| mm::buddy::alloc(0)).collect();
        if pages.len() != 4 { t.check(false, "allocate 4 pages"); return t; }
        let (l1, l2, l3, code) = (pages[0], pages[1], pages[2], pages[3]);
        unsafe {
            for p in &pages { core::ptr::write_bytes(mm::phys_to_virt(*p) as *mut u8, 0, 4096); }
            let w = |pa: usize, idx: usize, v: u64| (mm::phys_to_virt(pa) as *mut u64).add(idx).write_volatile(v);
            w(l1, (IPA >> 30) as usize, l2 as u64 | 3);
            w(l2, ((IPA >> 21) & 0x1FF) as usize, l3 as u64 | 3);
            // page: MemAttr WB (0b1111<<2), S2AP RW, SH inner, AF; XN clear (executable)
            w(l3, ((IPA >> 12) & 0x1FF) as usize, code as u64 | 3 | (0xF << 2) | (3 << 6) | (3 << 8) | (1 << 10));
            (mm::phys_to_virt(code) as *mut u32).write_volatile(0xD400_0002); // hvc #0
            let va = mm::phys_to_virt(code);
            core::arch::asm!("dc civac, {0}", "dsb ish", "ic ialluis", "dsb ish", "isb", in(reg) va, options(nostack));
        }
        let parange: u64;
        unsafe { core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) parange, options(nomem, nostack)); }
        // T0SZ=32 (4 GiB IPA), SL0=1 (start L1), WB/WB/IS, 4K granule, PS=PARange, RES1 bit 31
        let vtcr = 32 | (1 << 6) | (1 << 8) | (1 << 10) | (3 << 12) | ((parange & 0xF).min(6) << 16) | (1 << 31);
        unsafe { core::arch::asm!("msr vtcr_el2, {}", "isb", in(reg) vtcr, options(nomem, nostack)); }
        let mut hw = VcpuHw::new_boot(IPA);
        hw.vttbr = l1 as u64 | (0x7E57u64 << 48);
        hw.vtcr = vtcr; // VTCR is per VM (kvmfix1): enter loads it from VcpuHw
        hw.gp[5] = 0x1234_5678;
        hw.vmpidr = 0x8000_0000;
        let hcr_before = hyp::host_hcr();
        // A host IRQ pending at entry (tick) exits the guest before its first instruction
        // (EXIT_IRQ, stale ESR): re-enter until the guest reaches its hvc.
        let mut r = unsafe { enter(&mut hw) };
        let mut irq_exits = 0;
        while r.kind == arch_aarch64::kvm::hw::EXIT_IRQ && irq_exits < 64 {
            irq_exits += 1;
            r = unsafe { enter(&mut hw) };
        }
        say!("kvmswitch: irq_exits={}", irq_exits);
        say!("kvmswitch: kind={} esr={:#x} far={:#x} hpfar={:#x} pc={:#x}", r.kind, r.esr, r.far, r.hpfar, hw.pc);
        t.check(r.kind == arch_aarch64::kvm::hw::EXIT_SYNC, "exit kind is sync");
        t.check(matches!(arch_aarch64::kvm::esr::decode_raw(&r), arch_aarch64::kvm::esr::Exit::Hvc { imm: 0 }), "exit decodes as hvc #0");
        t.check(hw.pc == IPA + 4, "guest pc is the instruction after hvc");
        t.check(hw.gp[5] == 0x1234_5678, "guest x5 survived the round trip");
        t.check(hyp::host_hcr() == hcr_before && hyp::vhe(), "host HCR_EL2 restored (TGE/E2H)");
        for p in pages { mm::buddy::free(p, 0); }
    }
    t
}

// ── svmswitch (x86 SVM world switch, lane svmhost) ─────────────────────────

#[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
static SVM_STOP: AtomicBool = AtomicBool::new(false);
#[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
static SVM_RUN_CPU: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
static SVM_NMI_SENT: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
static SVM_KICK_SENT: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
static SVM_HELPERS: AtomicU32 = AtomicU32::new(0);

/// Real-mode guest without nested paging (guest physical = host physical): `mov dx,0x80; mov al,0x42;
/// out dx,al; vmmcall; hlt` at 0, `jmp $` at 16. Every entry must leave the host's CPU state untouched,
/// with NMIs and kick IPIs aimed at the CPU that runs the guest and spinner threads that preempt and
/// migrate the test thread between entries. Needs an SVM host (nested: QEMU `-cpu host,+svm` or TCG
/// `-cpu max`) and a `drv-kvm` build, otherwise SKIP.
fn t_svmswitch() -> T {
    let mut t = T::new("svmswitch");
    #[cfg(not(all(target_arch = "x86_64", feature = "drv-kvm")))]
    { t.skip("needs x86_64 + drv-kvm"); }
    #[cfg(all(target_arch = "x86_64", feature = "drv-kvm"))]
    {
        use ::kvm::x86::vmcb::{self, Vmcb, w3, w4, exit, int_ctl};
        use arch_x86_64::kvm::svm;
        let caps = match svm::caps() { Some(c) => c, None => { t.skip("no usable SVM on this CPU"); return t; } };
        say!("svmswitch: caps {:?}", caps);
        // Pure ASID generation logic: 3 guest ASIDs of nasid=4, then the generation advances with a full flush.
        {
            let st = svm::AsidCpu::new();
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (s, tlb) = svm::asid_assign(&st, 0, svm::AsidSlot::default(), 4, true, false);
                seen.push((s.asid, s.gen, tlb));
            }
            t.check(seen == [(1, 1, 0), (2, 1, 0), (3, 1, 0)], &format!("asids 1,2,3 in generation 1 ({:?})", seen));
            let (s, tlb) = svm::asid_assign(&st, 0, svm::AsidSlot::default(), 4, true, false);
            let slot = s;
            t.check(slot.asid == 1 && slot.gen == 2 && tlb == 1, &format!("exhaustion: generation 2, asid 1, flush all ({:?} tlb {})", slot, tlb));
            let (s2, tlb2) = svm::asid_assign(&st, 0, slot, 4, true, false);
            t.check(s2 == slot && tlb2 == 0, "same CPU and generation keeps the asid, no flush");
            let (_, tlb3) = svm::asid_assign(&st, 0, slot, 4, true, true);
            t.check(tlb3 == 3, "flush request with FlushByAsid is TLB_CTL 3");
            let (s4, _) = svm::asid_assign(&st, 1, slot, 4, false, false);
            t.check(s4.cpu == 1 && s4 != slot, "a vCPU on another CPU gets a fresh asid there");
        }
        let al = |order: usize| -> Option<usize> { let p = mm::buddy::alloc(order)?; unsafe { core::ptr::write_bytes(mm::phys_to_virt(p) as *mut u8, 0, 4096usize << order); } Some(p) };
        let (vm_pa, code_pa, iopm_pa, msrpm_pa) = match (al(0), al(0), al(2), al(1)) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            _ => { t.check(false, "allocate guest pages"); return t; }
        };
        unsafe {
            core::ptr::write_bytes(mm::phys_to_virt(iopm_pa) as *mut u8, 0xFF, 3 * 4096);
            let code = core::slice::from_raw_parts_mut(mm::phys_to_virt(code_pa) as *mut u8, 4096);
            code[..10].copy_from_slice(&[0xBA, 0x80, 0x00, 0xB0, 0x42, 0xEE, 0x0F, 0x01, 0xD9, 0xF4]);
            code[16] = 0xEB; code[17] = 0xFE;
            let v = &mut *(mm::phys_to_virt(vm_pa) as *mut Vmcb);
            let c = &mut v.control;
            c.intercepts[vmcb::W3] = w3::INTR | w3::NMI | w3::HLT | w3::IOIO_PROT;
            c.intercepts[vmcb::W4] = w4::VMRUN | w4::VMMCALL;
            c.iopm_base_pa = iopm_pa as u64;
            c.msrpm_base_pa = msrpm_pa as u64;
            c.int_ctl = int_ctl::V_INTR_MASKING;
            let s = &mut v.save;
            let seg = |attr: u16| vmcb::VmcbSeg { selector: 0, attrib: attr, limit: 0xFFFF, base: 0 };
            s.es = seg(0x93); s.ss = seg(0x93); s.ds = seg(0x93); s.fs = seg(0x93); s.gs = seg(0x93);
            s.cs = vmcb::VmcbSeg { selector: (code_pa >> 4) as u16, attrib: 0x9B, limit: 0xFFFF, base: code_pa as u64 };
            s.gdtr = vmcb::VmcbSeg { selector: 0, attrib: 0, limit: 0xFFFF, base: 0 };
            s.idtr = s.gdtr;
            s.ldtr = seg(0x82);
            s.tr = seg(0x8B);
            s.efer = 1 << 12;
            s.cr0 = 0x10;
            s.rflags = 2;
            s.dr6 = 0xFFFF_0FF0;
            s.dr7 = 0x400;
            s.g_pat = 0x0007_0406_0007_0406;
            s.rsp = 0x1000;
            let mut chk = *v;
            chk.control.asid = 1;
            if let Err(e) = vmcb::check(&chk, 48, caps.nasid) { t.check(false, &format!("vmcb::check: {:?}", e)); return t; }
        }
        // The VMCB is written by hardware behind the compiler's back: all later access is volatile.
        let vp = mm::phys_to_virt(vm_pa) as *mut Vmcb;
        macro_rules! rd { ($($f:tt)+) => { unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*vp).$($f)+)) } }; }
        let mut hw = svm::HwVcpu::new(vp as *mut u8, vm_pa as u64, 1);
        hw.switch_tsc_aux = caps.rdtscp;
        hw.tsc_aux = 0x5A5A;
        let host_xcr0 = {
            let (lo, hi): (u32, u32);
            let cr4: u64;
            unsafe { core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack)); }
            if cr4 & (1 << 18) != 0 && caps.xsave {
                unsafe { core::arch::asm!("xgetbv", in("ecx") 0u32, out("eax") lo, out("edx") hi, options(nomem, nostack)); }
                ((hi as u64) << 32) | lo as u64
            } else { 0 }
        };

        // First entry: the instruction stream and its three exits.
        let ncpu = sched::active_cpu_count();
        svm::nmi_capture(true);
        SVM_STOP.store(false, Ordering::Release);
        SVM_HELPERS.store(0, Ordering::Release);
        let mut spawned = 0;
        for i in 0..ncpu + 1 {
            let ok = kthread::spawn("svmspin", move || {
                let mut x = i as u64;
                while !SVM_STOP.load(Ordering::Acquire) { for _ in 0..20_000 { x = x.wrapping_mul(6364136223846793005).wrapping_add(1); } core::hint::black_box(x); kthread::yield_now(); }
                SVM_HELPERS.fetch_add(1, Ordering::AcqRel);
            }).is_some();
            if ok { spawned += 1; }
        }
        let sender = kthread::spawn("svmipi", || {
            while !SVM_STOP.load(Ordering::Acquire) {
                let cpu = SVM_RUN_CPU.load(Ordering::Acquire);
                for _ in 0..3 {
                    unsafe { arch_x86_64::smp::arch_send_nmi(cpu); }
                    SVM_NMI_SENT.fetch_add(1, Ordering::Relaxed);
                    let t0 = now(); while now() - t0 < 50_000 { core::hint::spin_loop(); }
                }
                svm::kick(cpu);
                SVM_KICK_SENT.fetch_add(1, Ordering::Relaxed);
                kthread::msleep(1);
            }
            SVM_HELPERS.fetch_add(1, Ordering::AcqRel);
        }).is_some();
        let helpers = spawned + sender as u32;

        let if0: u64; unsafe { core::arch::asm!("pushfq", "pop {}", out(reg) if0); }
        let ic0: Vec<u32> = (0..ncpu).map(irqctx::irq_count).collect();
        say!("svmswitch: thread RFLAGS.IF={} ncpu={}", (if0 >> 9) & 1, ncpu);
        const ITERS: u32 = 3400;
        let (mut entries, mut async_exits, mut nmi_exits, mut abi_bad, mut changed, mut bad_exit) = (0u64, 0u64, 0u64, 0u32, 0u32, 0u32);
        let (mut migrations, mut last_cpu) = (0u32, usize::MAX);
        let mut gpr_ok = true;
        let mut asid_ok = true;
        let nasid = caps.nasid;
        let t0 = now();
        'iter: for i in 0..ITERS {
            // Per-iteration guest-visible knobs: SPEC_CTRL (MSR swap mode) and XCR0 alternate.
            hw.spec_ctrl = (i & 1) as u64 * (caps.spec_ctrl && !caps.v_spec_ctrl) as u64;
            hw.xcr0 = if i & 2 != 0 && host_xcr0 > 1 { 1 } else { 0 };
            hw.gpr = [0; 14];
            hw.gpr[2] = 0xAAAA_BBBB_CCCC_0000; // rdx upper bits survive `mov dx, imm16`
            hw.gpr[1] = 0x1357_9BDF_1357_9BDF; // rcx: must not leak back into host
            unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!((*vp).save.rip), 0); core::ptr::write_volatile(core::ptr::addr_of_mut!((*vp).save.rax), 0); }
            let mut want = [exit::IOIO, exit::VMMCALL, exit::HLT].into_iter();
            let mut expect = want.next();
            while let Some(code) = expect {
                let mut tries = 0;
                loop {
                    let out = match unsafe { svm::run(&mut hw, true, None) } { Ok(o) => o, Err(e) => { t.check(false, &format!("run failed: {:?}", e)); break 'iter; } };
                    entries += 1;
                    if out.cpu != last_cpu { if last_cpu != usize::MAX { migrations += 1; } last_cpu = out.cpu; SVM_RUN_CPU.store(out.cpu, Ordering::Release); }
                    if out.abi_bad != 0 { abi_bad += 1; }
                    if out.state_changed { changed += 1; }
                    if hw.asid.asid == 0 || hw.asid.asid >= nasid { asid_ok = false; }
                    let ec = rd!(control.exit_code);
                    if ec == exit::INTR || ec == exit::NMI {
                        async_exits += 1; if ec == exit::NMI { nmi_exits += 1; }
                        tries += 1;
                        if tries > 100_000 { bad_exit += 1; break 'iter; }
                        continue;
                    }
                    if ec != code { bad_exit += 1; say!("svmswitch: iter {} expected exit {:#x}, got {:#x} info1 {:#x} rip {:#x}", i, code, ec, rd!(control.exit_info_1), rd!(save.rip)); break 'iter; }
                    break;
                }
                match code {
                    exit::IOIO => {
                        if rd!(control.exit_info_1) >> 16 != 0x80 || rd!(control.exit_info_1) & 1 != 0 || rd!(control.exit_info_2) != 6 || rd!(save.rax) & 0xFF != 0x42 { bad_exit += 1; break 'iter; }
                        if hw.gpr[2] != 0xAAAA_BBBB_CCCC_0080 { gpr_ok = false; }
                        let next = rd!(control.exit_info_2);
                        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!((*vp).save.rip), next); }
                    }
                    exit::VMMCALL => { if rd!(save.rip) != 6 { bad_exit += 1; break 'iter; } unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!((*vp).save.rip), 9); } }
                    _ => {}
                }
                expect = want.next();
            }
            if i % 512 == 0 { kthread::yield_now(); } // let the spinners take the CPU between entries
        }
        let dt = now() - t0;
        say!("svmswitch: host irq counts per cpu {:?} -> {:?}", ic0, (0..ncpu).map(irqctx::irq_count).collect::<Vec<_>>());
        say!("svmswitch: last exit {:#x} info1 {:#x} info2 {:#x} intr_state {:#x} int_ctl {:#x}", rd!(control.exit_code), rd!(control.exit_info_1), rd!(control.exit_info_2), rd!(control.int_state), rd!(control.int_ctl));
        say!("svmswitch: {} entries in {} ms, {} async exits ({} NMI), {} migrations, last asid {} gen {}", entries, dt / 1_000_000, async_exits, nmi_exits, migrations, hw.asid.asid, hw.asid.gen);
        t.check(entries >= 10_000 && bad_exit == 0, &format!("{} entries, every exit as expected (bad {})", entries, bad_exit));
        t.check(abi_bad == 0, &format!("callee-saved registers preserved and guest GPRs cleared on every entry (bad {})", abi_bad));
        t.check(changed == 0, &format!("host CPU state identical after every entry (changed {})", changed));
        t.check(gpr_ok, "guest GPRs round-trip through the context");
        t.check(asid_ok, "asid stayed in 1..nasid");

        // Kick exits a spinning guest.
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!((*vp).save.rip), 16); }
        let mut kicked = false;
        let k0: u64 = (0..ncpu.max(1)).map(svm::kick_count).sum();
        for _ in 0..20_000 {
            let out = match unsafe { svm::run(&mut hw, false, None) } { Ok(o) => o, Err(_) => break };
            SVM_RUN_CPU.store(out.cpu, Ordering::Release);
            if rd!(control.exit_code) == exit::INTR { kicked = true; }
            let k1: u64 = (0..ncpu.max(1)).map(svm::kick_count).sum();
            if kicked && k1 > k0 { break; }
        }
        let k1: u64 = (0..ncpu.max(1)).map(svm::kick_count).sum();
        t.check(kicked && k1 > k0, &format!("kick vector 0xFC reaches a spinning guest (exit INTR, kicks {} -> {})", k0, k1));

        SVM_STOP.store(true, Ordering::Release);
        let t1 = now();
        while SVM_HELPERS.load(Ordering::Acquire) < helpers && now() - t1 < 2_000_000_000 { kthread::msleep(2); }
        let sent = SVM_NMI_SENT.load(Ordering::Relaxed);
        let got: u64 = (0..ncpu.max(1)).map(svm::nmi_count).sum();
        svm::nmi_capture(false);
        say!("svmswitch: NMIs sent {} seen by the host {}, kicks sent {}", sent, got, SVM_KICK_SENT.load(Ordering::Relaxed));
        t.check(got > 0 && got <= sent + 16, "host NMI handler ran under load (and saw no more than were sent, a few probe NMIs aside)");
        if ncpu > 1 { say!("svmswitch: cpu migrations during the run: {}", migrations); }
        if caps.auto_ibrs {
            let e = unsafe { arch_x86_64::apic::rdmsr(0xC000_0080) };
            t.check(e & (1 << 21) != 0, "EFER.AIBRSE set on the CPU that ran the guest");
        }
        t.check(svm::caps() == Some(caps), "capabilities are stable");
        sched::preempt_disable();
        svm::emergency_disable();
        let efer_off = unsafe { arch_x86_64::apic::rdmsr(0xC000_0080) } & (1 << 12) == 0;
        sched::preempt_enable();
        t.check(efer_off, "emergency_disable clears EFER.SVME");
        mm::buddy::free(vm_pa, 0); mm::buddy::free(code_pa, 0); mm::buddy::free(iopm_pa, 2); mm::buddy::free(msrpm_pa, 1);
    }
    t
}

// ── irqctx ──────────────────────────────────────────────────────────────────

static IRQCTX_SEEN: AtomicU32 = AtomicU32::new(0);

extern "C" fn irqctx_cb(_c: usize) {
    let mut v = 1;
    if irqctx::in_irq() { v |= 2; }
    if !irqctx::can_sleep() { v |= 4; }
    if irqctx::irq_depth() >= 1 { v |= 8; }
    IRQCTX_SEEN.store(v, Ordering::Release);
}

static IRQ_KILL: AtomicUsize = AtomicUsize::new(0);

/// What ^C on the serial line does in the interrupt that receives it, for a group that does not exist: 1 + the heap requests.
extern "C" fn irq_kill_cb(_c: usize) {
    let n0 = mm::slab::irq_heap_requests();
    let r = sched::kill_pgrp(0x7fff_fff0, 0, sched::SigInfo::KERNEL);
    IRQ_KILL.store(if r == -3 { 1 + mm::slab::irq_heap_requests() - n0 } else { usize::MAX }, Ordering::Release);
}

const BIG_GROUP: sched::task::Pid = 0x7fff_ffe0;
const BIG_MEMBERS: usize = 150;
static BIG_KILL: AtomicUsize = AtomicUsize::new(usize::MAX);

/// ^C on the serial line for a group of more than 64 processes: the result and the heap requests of the interrupt.
extern "C" fn irq_big_kill_cb(_c: usize) {
    let n0 = mm::slab::irq_heap_requests();
    let r = sched::kill_pgrp(BIG_GROUP, 28, sched::SigInfo::KERNEL);
    BIG_KILL.store(if r == 0 { mm::slab::irq_heap_requests() - n0 } else { usize::MAX - 1 }, Ordering::Release);
}

fn t_irqctx() -> T {
    let mut t = T::new("irqctx");
    {
        let tm = HrTimer::new(irq_kill_cb, 0, TimerMode::Irq);
        tm.start(5_000_000, 0);
        let t0 = now();
        while IRQ_KILL.load(Ordering::Acquire) == 0 && now() - t0 < 1_000_000_000 { kthread::msleep(2); }
        let v = IRQ_KILL.load(Ordering::Acquire);
        t.check(v == 1, &format!("a signal to a process group from an interrupt takes nothing from the heap ({:#x})", v));
    }
    {
        // A group of more than 64 members, signalled from an interrupt: every member gets it, and the heap is not asked.
        let seen = Arc::new(AtomicUsize::new(0));
        let placed = Arc::new(AtomicUsize::new(0));
        let mut ths = Vec::new();
        for _ in 0..BIG_MEMBERS {
            let (seen, placed) = (seen.clone(), placed.clone());
            match kthread::spawn("ktest-bigpg", move || {
                sched::set_pgid(sched::current_pid(), BIG_GROUP);
                placed.fetch_add(1, Ordering::AcqRel);
                let mut got = false;
                while !kthread::should_stop() {
                    if !got && sched::shared_pending_signals() & (1 << 27) != 0 { got = true; seen.fetch_add(1, Ordering::AcqRel); }
                    kthread::msleep(2);
                }
            }) { Some(h) => ths.push(h), None => break }
        }
        let t0 = now();
        while placed.load(Ordering::Acquire) < ths.len() && now() - t0 < 5_000_000_000 { kthread::msleep(5); }
        BIG_KILL.store(usize::MAX, Ordering::Release);
        let tm = HrTimer::new(irq_big_kill_cb, 0, TimerMode::Irq);
        tm.start(5_000_000, 0);
        let t1 = now();
        while BIG_KILL.load(Ordering::Acquire) == usize::MAX && now() - t1 < 1_000_000_000 { kthread::msleep(2); }
        let v = BIG_KILL.load(Ordering::Acquire);
        t.check(ths.len() > 64, &format!("{} members of the large group started", ths.len()));
        t.check(v == 0, &format!("a signal to a group of more than 64 from an interrupt takes nothing from the heap ({:#x})", v));
        let t2 = now();
        while seen.load(Ordering::Acquire) < ths.len() && now() - t2 < 3_000_000_000 { kthread::msleep(5); }
        t.check(seen.load(Ordering::Acquire) == ths.len(), &format!("every member of the large group has the signal ({} of {})", seen.load(Ordering::Acquire), ths.len()));
        for h in &ths { h.request_stop(); }
        for h in ths { h.join(); }
    }
    t.check(!irqctx::in_irq() && !irqctx::in_interrupt() && irqctx::irq_depth() == 0, "thread context is not IRQ context");
    t.check(irqctx::can_sleep(), "thread context may sleep");
    let c0 = (0..sched::active_cpu_count()).map(irqctx::irq_count).sum::<u32>();
    let tm = HrTimer::new(irqctx_cb, 0, TimerMode::Irq);
    tm.start(5_000_000, 0);
    let t0 = now();
    while IRQCTX_SEEN.load(Ordering::Acquire) == 0 && now() - t0 < 1_000_000_000 { kthread::msleep(2); }
    let v = IRQCTX_SEEN.load(Ordering::Acquire);
    t.check(v == 15, &format!("hrtimer IRQ callback sees in_irq, depth>=1, !can_sleep (flags {:#x})", v));
    let c1 = (0..sched::active_cpu_count()).map(irqctx::irq_count).sum::<u32>();
    t.check(c1 > c0, &format!("irq_enter counted interrupts ({} -> {})", c0, c1));
    t.check(irqctx::irq_depth() == 0, "nesting counter back to 0 in the thread");
    {
        let l = KSpinLock::new(0u32);
        let g = l.lock();
        t.check(!irqctx::can_sleep() && irqctx::sleep_forbidden_reason() == Some("holding a KSpinLock"),
            "holding a KSpinLock forbids sleeping");
        let v0 = irqctx::sleep_violations();
        let s = KSemaphore::new(0);
        let t1 = now();
        let got = s.down_timeout(3_000_000);
        let dt = now() - t1;
        t.check(!got && dt >= 3_000_000, &format!("down_timeout under a spinlock spins and times out ({} us)", dt / 1000));
        t.check(irqctx::sleep_violations() == v0 + 1, "sleep-in-atomic detected and counted");
        drop(g);
    }
    t.check(irqctx::can_sleep() && irqctx::atomic_depth() == 0, "released: may sleep again");
    sched::preempt_disable();
    t.check(irqctx::sleep_forbidden_reason() == Some("preemption disabled"), "preempt_disable forbids sleeping");
    sched::preempt_enable();
    // A task inside a nofail scope: its group's kill is held, so the OOM pick must not choose it (no stacking of held kills).
    if let Some(pool) = mm::slab::nofail::Pool::new(1) {
        let _sc = mm::slab::nofail::scope(&pool, 0);
        let (held, skipped) = sched::oom::scoped_group_is_skipped();
        t.check(held && skipped, &format!("oom: the group of a task inside a nofail scope is held and not picked (held {} skipped {})", held, skipped));
        // For other tasks a scope counts only while it waits for memory: this one does not, so they may pick its group.
        let mut ids = [0usize; 16];
        let n = mm::slab::nofail::waiting_ids(&mut ids);
        t.check(!ids[..n].contains(&(sched::current_pid() as usize)), "oom: a nofail scope that is not waiting for memory does not shield its group");
    } else { t.check(false, "oom: no memory for the nofail pool of the held-group test"); }
    // The task that waits for memory in a scope is itself the last victim: it is given up, another process is judged.
    let wrong = sched::oom::self_held_failures();
    t.check(wrong.is_empty(), &format!("oom: a victim that waits inside its own nofail scope is given up ({:?})", wrong));
    let wrong = sched::oom::wb::next_failures();
    t.check(wrong.is_empty(), &format!("oom: write-back goes on while it gets somewhere, before a process is ended ({:?})", wrong));
    let wrong = sched::oom::for_kernel_failures();
    t.check(wrong.is_empty(), &format!("oom: who holds a lock others wait for does not wait for write-back as long as a program ({:?})", wrong));
    // A call of a threaded program holds its file for itself: the shortage in it is judged as that of any program.
    match vfs_server::test_file_ref() {
        Some(f) => {
            let k0 = sched::ksync::current_klocks();
            let (soon, late) = (sched::oom::would_end_one(5_000), sched::oom::would_end_one(31_000));
            let lock = { let _s = sched::ksync::must_finish(); sched::oom::would_end_one(5_000) };
            drop(f);
            let k1 = sched::ksync::current_klocks();
            t.check(!soon && late && lock && k0 == k1 + 1, &format!("oom: with a file in use a program waits for write-back as long as without ({} {} {} {} {})", soon, late, lock, k0, k1));
        }
        None => t.check(false, "oom: no open file description for the test"),
    }
    let wrong = fscore::kstore::OomWait::failures();
    t.check(wrong.is_empty(), &format!("oom: a write that waits for memory goes on while write-back gets somewhere, not for ever ({:?})", wrong));
    t
}

// ── ksyncsleep ──────────────────────────────────────────────────────────────

static KS_DONE: AtomicU32 = AtomicU32::new(0);
static KS_COMP: KCompletion = KCompletion::new();
static KS_SEM: KSemaphore = KSemaphore::new(0);

extern "C" fn ks_irq_cb(_c: usize) {
    KS_DONE.store(1, Ordering::Release);
    KS_COMP.complete();
    KS_SEM.up();
}

/// Sleep-in-atomic detection (`ksync.atomic_sleep`). Count-only mode stands in
/// for strict so the boot survives:
///  (a) each atomic context (spin::Mutex, KSpinLock, preempt-off) is detected
///      and the trip names THIS file and the caller's line (`#[track_caller]`);
///  (b) strict mode trips (the real knob panics at exactly this point);
///  (c) LIVENESS check, not a policy test: a spin::Mutex-held wait on an
///      IRQ-driven completion still ends (the fallback spins with IRQ windows).
fn t_ksyncsleep() -> T {
    let mut t = T::new("ksyncsleep");
    static M: spin::Mutex<u32> = spin::Mutex::new(0);
    irqctx::set_atomic_sleep_mode(irqctx::ATOMIC_SLEEP_COUNT);
    let s = KSemaphore::new(0);
    let n0 = irqctx::atomic_sleep_trips();
    let line0 = line!() + 2;
    { let _g = M.lock();
      let _ = s.down_timeout(2_000_000); }
    let site = irqctx::last_trip_site();
    t.check(irqctx::atomic_sleep_trips() == n0 + 1, "(b) sleep under a spin::Mutex trips strict mode");
    t.check(site.map_or(false, |l| l.file().ends_with("ktest.rs") && l.line() == line0),
        &format!("(a) the trip names the caller's site (got {:?}, want ktest.rs:{})", site.map(|l| (l.file(), l.line())), line0));
    { let l = KSpinLock::new(0u32); let _g = l.lock();
      let _ = s.down_timeout(2_000_000); }
    t.check(irqctx::atomic_sleep_trips() == n0 + 2, "(a) KSpinLock holder trips");
    sched::preempt_disable();
    let _ = s.down_timeout(2_000_000);
    sched::preempt_enable();
    t.check(irqctx::atomic_sleep_trips() == n0 + 3, "(a) preempt-off section trips");
    let _ = s.down_timeout(2_000_000);
    t.check(irqctx::atomic_sleep_trips() == n0 + 3, "a plain sleeping context does not trip");
    irqctx::set_atomic_sleep_mode(irqctx::ATOMIC_SLEEP_WARN);
    for round in 0..2 {
        KS_DONE.store(0, Ordering::Release);
        let tm = HrTimer::new(ks_irq_cb, 0, TimerMode::Irq);
        let g = M.lock();
        let t0 = now();
        tm.start(20_000_000, 0);
        let ok = if round == 0 { KS_COMP.wait_timeout(2_000_000_000) } else { KS_SEM.down_timeout(2_000_000_000) };
        let dt = now() - t0;
        drop(g);
        t.check(ok && dt < 1_500_000_000, &format!("(c) liveness round {}: IRQ completion under a spin::Mutex ends the wait ({} ms)", round, dt / 1_000_000));
        tm.cancel();
        while KS_SEM.try_down() {}
    }
    t.check(irqctx::can_sleep() && sched::spinheld::held() == 0, "released: may sleep again");
    t
}

/// lockdep-lite (`lockdep=1` on the command line; SKIP otherwise): the pure
/// checker against one seeded violation per rule, then a deliberate inversion
/// on the live hooks (fake IRQ nesting around real `KSpinLock`s and a
/// `spin::Mutex`). Its log lines carry `[LOCKDEP-SELFTEST]`.
fn t_lockdep() -> T {
    let mut t = T::new("lockdep");
    if !sched::lockdep::on() { t.skip("lockdep=1 not on the command line"); return t; }
    let (n, bad) = sched::lockdep::selftest();
    t.check(bad == 0, &format!("checker core: {} seeded violations / correct variants ({} wrong)", n, bad));
    static A: sched::ksync::KSpinLock<u32> = sched::ksync::KSpinLock::new(0);
    static B: sched::ksync::KSpinLock<u32> = sched::ksync::KSpinLock::new(0);
    static C: sched::ksync::KSpinLock<u32> = sched::ksync::KSpinLock::new(0);
    static M: spin::Mutex<u32> = spin::Mutex::new(0);
    let prev = sched::lockdep::mode();
    sched::lockdep::set_mode(1);
    sched::lockdep::selftest_mark(true);
    let f = sched::ksync::irq_save();
    let clean = sched::lockdep::selftest_irq_inside();
    sched::ksync::irq_restore(f);
    t.check(clean, "an interrupt inside the checker leaves no entry or save counted");
    let n0 = sched::lockdep::nreports();
    // Pretend handler: A then B (counts as IRQ context), then a plain spin lock.
    let f = sched::ksync::irq_save();
    irqctx::irq_enter();
    { let _a = A.lock(); let _b = B.lock(); }
    let n1 = sched::lockdep::nreports();
    { let _m = M.lock(); }
    irqctx::irq_exit();
    sched::ksync::irq_restore(f);
    let n2 = sched::lockdep::nreports();
    t.check(n1 == n0, "correct handler: irqsafe locks in a fixed order are silent");
    t.check(n2 == n1 + 1, "IRQ takes a plain spin::Mutex is reported");
    // Task context: same order is silent, the inverted order is reported.
    { let _a = A.lock(); let _b = B.lock(); }
    let n3 = sched::lockdep::nreports();
    { let _b = B.lock(); let _a = A.lock(); }
    let n4 = sched::lockdep::nreports();
    t.check(n3 == n2, "task takes A then B: silent");
    t.check(n4 == n3 + 1, "task takes B then A: inversion reported");
    { let _c = C.lock(); let _a = A.lock(); }
    t.check(sched::lockdep::nreports() == n4, "unrelated order C then A: silent");
    // Locks of a kind (`LockKey`): K[i] stands for the i-th object.
    use sched::lockwatch::TrackedMutex;
    static KIND: spin::held::LockKey = spin::held::LockKey("ktest");
    static K: [spin::Mutex<u32>; 3] = [const { spin::Mutex::new(0) }; 3];
    static M2: spin::Mutex<u32> = spin::Mutex::new(0);
    let new = |f: &dyn Fn()| { let n = sched::lockdep::nreports(); f(); sched::lockdep::nreports() - n };
    t.check(new(&|| { let _k = K[0].lock_keyed(&KIND); let _m = M2.lock(); }) == 0, "a lock of a kind, then another lock: silent");
    t.check(new(&|| { let _m = M2.lock(); let _k = K[1].lock_keyed(&KIND); }) == 1, "the other order with another lock of the kind: reported");
    t.check(new(&|| { let _k = K[0].lock_keyed(&KIND); let _l = K[1].lock_keyed(&KIND); }) == 1, "two locks of a kind without the mark: reported");
    t.check(new(&|| { let _k = K[0].lock_keyed(&KIND); K[1].ld_enter(spin::held::LD_NESTED, Some(&KIND)); let _l = K[1].try_lock_quiet(); }) == 0, "two locks of a kind with the mark: silent");
    t.check(new(&|| { drop(K[0].lock_keyed(&KIND)); drop(K[2].lock_keyed(&KIND)); }) == 0, "one after the other: silent");
    // As two pipes: the id of a TrackedMutex is its kind.
    let (p, q) = (TrackedMutex::<u32>::new(sched::lockwatch::L_PIPE_RINGS, 0), TrackedMutex::<u32>::new(sched::lockwatch::L_PIPE_RINGS, 0));
    t.check(new(&|| { let _p = p.lock(); let _q = q.lock_nested(); }) == 0, "two tracked locks of an id with the mark: silent");
    t.check(new(&|| { let _p = p.lock(); let _q = q.lock(); }) == 1, "two tracked locks of an id without it: reported");
    sched::lockdep::selftest_mark(false);
    sched::lockdep::set_mode(prev);
    t
}

// ── sync ────────────────────────────────────────────────────────────────────

/// Some work, `n` rounds. The clock is read with interrupts masked, about a microsecond at a time: a gap of a millisecond there is a
/// pause of this CPU by the host, not something this kernel did, and goes into `pauses` (which never grows).
fn work_seeing_pauses(n: u32, pauses: &mut Vec<Span>) {
    let mut left = n;
    while left > 0 {
        let part = left.min(2000);
        left -= part;
        let f = sched::ksync::irq_save();
        let a = now();
        let mut x = 0u64;
        for _ in 0..part { x = x.wrapping_add(core::hint::black_box(1)); }
        let b = now();
        sched::ksync::irq_restore(f);
        if b - a > 1_000_000 && pauses.len() < pauses.capacity() { pauses.push((a, b)); }
    }
}

/// For the report of a long wait: who has the lock while nobody gets on with it, and what the CPUs do meanwhile. An owner that is
/// Ready while a CPU is idle is this kernel's fault; one that is Running while the clock goes on is the host's.
#[derive(Clone, Copy)]
struct Standstill {
    at: u64,
    /// How long the lock had not been taken by then.
    lasted: u64,
    owner: u32,
    waiters: usize,
    /// `slot::state_code`, CPU + 1 it runs on, CPU + 1 whose queue it is on, ns since it became ready.
    place: Option<(u8, u32, u32, u64)>,
    /// Of cpu0-3: the task there (0: none), how many wait in its queue, ns idle since boot.
    cpus: [(u32, u32, u64); 4],
    /// Virtual runtime and weight of the owner and of the task on each of these CPUs: a CPU that ticks passes over a Ready owner
    /// that is ahead of its own task.
    owner_vr: (u64, u32),
    vrs: [(u64, u32); 4],
    /// Names of these tasks, and the ticks each CPU has taken since boot: a CPU that takes none does not switch.
    names: [([u8; 15], usize); 4],
    ticks: [u32; 4],
    /// `sched::kwake_stats`: wake-ups put off to the next tick, and those of them that woke a task.
    put_off: (u64, u64),
}

impl Standstill {
    fn of(m: &sched::iolock::IoMutex<u64>, lasted: u64) -> Self {
        use sched::{cpuq, slot::SCHED};
        let r = Ordering::Relaxed;
        let (at, owner, k) = (now(), m.owner_pid(), sched::kwake_stats());
        let own = (0..mm::tasktab::cap()).map(|i| &SCHED[i]).find(|s| owner != 0 && s.m_pid.load(r) == owner && s.state.load(r) != 0);
        // Read once: a name must belong to the task whose numbers stand beside it.
        let on: [usize; 4] = core::array::from_fn(|c| cpuq::CURR[c].load(r) as usize);
        let pids = on.map(|on| if on == 0 { 0 } else { SCHED[on - 1].m_pid.load(r) });
        Standstill {
            at, lasted, owner, waiters: m.waiters().0,
            owner_vr: own.map_or((0, 0), |s| (s.vr.load(r), s.weight.load(r))),
            vrs: on.map(|on| if on == 0 { (0, 0) } else { (SCHED[on - 1].vr.load(r), SCHED[on - 1].weight.load(r)) }),
            ticks: core::array::from_fn(sched::local_ticks),
            place: own.map(|s| {
                let since = s.ready_since.load(r);
                (s.state.load(r), s.on_cpu.load(r), s.on_rq.load(r), if since == 0 { 0 } else { at.saturating_sub(since) })
            }),
            cpus: core::array::from_fn(|c| (pids[c], cpuq::NR_QUEUED[c].load(r), sched::cpu_idle_ns(c))),
            // Last: this one takes locks.
            names: pids.map(|pid| {
                let mut b = [0u8; 15];
                let n = if pid == 0 { 0 } else { sched::comm_of(pid, &mut b) };
                (b, n)
            }),
            put_off: (k.2, k.3),
        }
    }

    fn text(&self) -> String {
        let place = match self.place {
            Some((state, on, queue, since)) => format!("{}, on cpu {}, in the queue of cpu {}, ready for {} us",
                ["?", "Ready", "Running", "Blocked", "Stopped", "Zombie"].get(state as usize).unwrap_or(&"?"), on as i32 - 1, queue as i32 - 1, since / 1000),
            None => String::from("no task"),
        };
        format!("[not taken for {} us: owner {} ({}), {} waiters; cpu0-3 (task, queued, idle us) {:?}, names {:?}, ticks {:?}; (vruntime, weight) of the owner {:?}, of the tasks on cpu0-3 {:?}; wake-ups put off {}, paid {}]",
            self.lasted / 1000, self.owner, place, self.waiters, self.cpus.map(|c| (c.0, c.1, c.2 / 1000)),
            self.names.each_ref().map(|(b, n)| core::str::from_utf8(&b[..*n]).unwrap_or("?")), self.ticks, self.owner_vr, self.vrs, self.put_off.0, self.put_off.1)
    }
}

struct SyncState {
    m: KMutex<u64>,
    inside: AtomicU32,
    max_inside: AtomicU32,
    rw: KRwLock<u32>,
    readers_now: AtomicU32,
    readers_max: AtomicU32,
    writer_saw_readers: AtomicU32,
    sem: KSemaphore,
    sem_waiters_seen: AtomicBool,
    wq: KWaitQueue,
    flag: AtomicU32,
    woke: AtomicU32,
}

extern "C" fn sem_up_cb(ctx: usize) {
    let s = unsafe { &*(ctx as *const SyncState) };
    s.sem_waiters_seen.store(s.sem.has_waiters(), Ordering::Release);
    s.sem.up();
}

extern "C" fn wq_set_cb(ctx: usize) {
    let s = unsafe { &*(ctx as *const SyncState) };
    s.flag.store(1, Ordering::Release);
    s.wq.wake_all();
}

fn t_sync() -> T {
    let mut t = T::new("sync");
    let st = Arc::new(SyncState {
        m: KMutex::new(0), inside: AtomicU32::new(0), max_inside: AtomicU32::new(0),
        rw: KRwLock::new(0), readers_now: AtomicU32::new(0), readers_max: AtomicU32::new(0),
        writer_saw_readers: AtomicU32::new(0),
        sem: KSemaphore::new(0), sem_waiters_seen: AtomicBool::new(false),
        wq: KWaitQueue::new(), flag: AtomicU32::new(0), woke: AtomicU32::new(0),
    });

    // Mutex: 4 threads x 200 increments, sleeping inside now and then.
    let t0 = now();
    let mut ths = Vec::new();
    for i in 0..4u32 {
        let s = st.clone();
        ths.push(kthread::spawn("ktest-mtx", move || {
            for k in 0..200u32 {
                let mut g = s.m.lock();
                let n = s.inside.fetch_add(1, Ordering::AcqRel) + 1;
                s.max_inside.fetch_max(n, Ordering::AcqRel);
                let v = *g;
                if k % 25 == (i * 5) { kthread::msleep(1); }
                *g = v + 1;
                s.inside.fetch_sub(1, Ordering::AcqRel);
                drop(g);
            }
        }).unwrap());
    }
    for th in &ths { th.join(); }
    let total = *st.m.lock();
    t.check(total == 800, &format!("mutex: 4x200 increments = {} in {} ms", total, (now() - t0) / 1_000_000));
    t.check(st.max_inside.load(Ordering::Acquire) == 1, "mutex: never two holders");

    // try_lock / lock_timeout against a holder.
    let s2 = st.clone();
    let times = Arc::new([const { AtomicU64::new(0) }; 2]);   // when the holder's sleep is due, and when it lets go
    let h = times.clone();
    let holder = kthread::spawn("ktest-hold", move || {
        let g = s2.m.lock();
        h[0].store(now() + 100_000_000, Ordering::Release);
        kthread::msleep(100);
        h[1].store(now(), Ordering::Release);
        drop(g);
    }).unwrap();
    kthread::msleep(20);
    t.check(st.m.try_lock().is_none(), "mutex: try_lock fails while held");
    let a = now();
    let r = st.m.lock_timeout(30_000_000);
    let dt = now() - a;
    t.check(r.is_none() && dt >= 30_000_000, &format!("mutex: lock_timeout(30ms) gives up after {} ms", dt / 1_000_000));
    drop(r);
    // The wait counts from the release: how late the holder woke from its sleep is not the mutex' doing, and is only reported.
    let steal = || -> [u64; 4] { core::array::from_fn(sched::cpu_steal_ns) };
    let (a, s0) = (now(), steal());
    let g = st.m.lock();
    let (b, s1) = (now(), steal());
    let (due, freed) = (times[0].load(Ordering::Acquire), times[1].load(Ordering::Acquire));
    drop(g);
    t.check(freed != 0 && b.saturating_sub(freed.max(a)) < 200_000_000,
        &format!("mutex: lock succeeds after the holder releases (released: {}, {} us before; the holder woke {} us late; the host kept cpu0-3 from running for {:?} us)",
            freed != 0, b.saturating_sub(freed.max(a)) / 1000, freed.saturating_sub(due) / 1000, core::array::from_fn::<u64, 4, _>(|c| (s1[c] - s0[c]) / 1000)));
    holder.join();
    t.check(st.m.try_lock().is_some(), "mutex: try_lock succeeds when free");

    // Spinning IoMutex (adaptive spin + owner-steal on release): contenders whose spin times out
    // must never park behind a lock nobody wakes them for (lost wakeup). Watchdog-bounded.
    {
        static IOM: sched::iolock::IoMutex<u64> = sched::iolock::IoMutex::new_spinning(0, "KTEST_IOM", 0);
        static DONE: AtomicU32 = AtomicU32::new(0);
        DONE.store(0, Ordering::Release);
        for i in 0..4u32 {
            let _ = kthread::spawn("ktest-iom", move || {
                for k in 0..3000u32 {
                    let mut g = IOM.lock();
                    // Hold times straddle the 4 us spin budget so spinners time out and enqueue.
                    let n = if (k + i) % 7 == 0 { 40_000 } else { 200 };
                    let mut x = 0u64;
                    for _ in 0..n { x = x.wrapping_add(core::hint::black_box(1)); }
                    *g += 1;
                    if k % 500 == 0 { kthread::msleep(1); }
                    drop(g);
                }
                DONE.fetch_add(1, Ordering::AcqRel);
            });
        }
        let t1 = now();
        while DONE.load(Ordering::Acquire) < 4 && now() - t1 < 20_000_000_000 { kthread::msleep(5); }
        t.check(DONE.load(Ordering::Acquire) == 4 && *IOM.lock() == 12_000, &format!("iolock: 4x3000 spin/steal contended, done {} total {}", DONE.load(Ordering::Acquire), *IOM.lock()));
    }

    // IoMutex convoy/starvation bound: 4 threads hammer the lock with no sleeps for 2 s. No single
    // wait may exceed 100 ms (a loaded host can stall a vCPU for 10+ ms, so a tighter bound flakes;
    // the fixed lock measures well under 5 ms) and no thread may get under a tenth of the mean
    // share, which is the real starvation detector.
    // The host can also stop the whole machine for longer than that. The threads see that while they hold the lock, a fifth
    // thread sees it the rest of the time, and exactly those times are taken off a wait that they are in.
    {
        static SPANS: KMutex<(Vec<Span>, Vec<Span>)> = KMutex::new((Vec::new(), Vec::new()));   // waits of 10 ms and more, pauses
        *SPANS.lock() = (Vec::new(), Vec::new());
        static IOM2: sched::iolock::IoMutex<u64> = sched::iolock::IoMutex::new_spinning(0, "KTEST_IOM2", 0);
        static CNT: [AtomicU32; 4] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
        static DONE2: AtomicU32 = AtomicU32::new(0);
        DONE2.store(0, Ordering::Release);
        let t0 = now();
        for i in 0..4usize {
            CNT[i].store(0, Ordering::Release);
            let _ = kthread::spawn("ktest-iom2", move || {
                let (mut waits, mut pauses) = (Vec::with_capacity(256), Vec::with_capacity(2048));
                let mut k = 0u32;
                while now() - t0 < 2_000_000_000 {
                    let a = now();
                    let mut g = IOM2.lock();
                    let b = now();
                    if b - a >= 10_000_000 && waits.len() < waits.capacity() { waits.push((a, b)); }
                    work_seeing_pauses(if (k as usize + i) % 7 == 0 { 40_000 } else { 200 }, &mut pauses);
                    *g += 1;
                    drop(g);
                    CNT[i].fetch_add(1, Ordering::Relaxed);
                    k += 1;
                }
                let mut s = SPANS.lock();
                s.0.append(&mut waits);
                s.1.append(&mut pauses);
                drop(s);
                DONE2.fetch_add(1, Ordering::AcqRel);
            });
        }
        static LOOKS: KMutex<Vec<Look>> = KMutex::new(Vec::new());
        LOOKS.lock().clear();
        static STILL: KMutex<Vec<Standstill>> = KMutex::new(Vec::new());
        STILL.lock().clear();
        static TICKS: AtomicU32 = AtomicU32::new(0);
        TICKS.store(0, Ordering::Release);
        let watch = kthread::spawn("ktest-pause", move || {
            let (mut pauses, mut looks) = (Vec::with_capacity(2048), Vec::with_capacity(4096));
            let mut ticked = (usize::MAX, 0);
            // When the lock was last seen to be taken, and how long a standstill must be for the next note of it.
            let (mut still, mut moved, mut due) = (Vec::with_capacity(64), (0, now()), 20_000_000);
            let look = || Look { at: now(), took: CNT.iter().map(|c| c.load(Ordering::Relaxed) as u64).sum(), withheld: core::array::from_fn(sched::cpu_steal_ns) };
            while DONE2.load(Ordering::Acquire) < 4 && now() - t0 < 20_000_000_000 {
                if looks.last().is_none_or(|l: &Look| now() - l.at >= 1_000_000) && looks.len() + 1 < looks.capacity() {
                    let l = look();
                    looks.push(l);
                    if l.took != moved.0 { (moved, due) = ((l.took, l.at), 20_000_000); }
                    if l.at - moved.1 >= due && still.len() < still.capacity() {
                        still.push(Standstill::of(&IOM2, l.at - moved.1));
                        due = (l.at - moved.1) * 2;
                    }
                }
                work_seeing_pauses(40_000, &mut pauses);
                // A kernel thread starts with interrupts masked: without this its CPU takes no tick, and no sleeper that
                // waits for that CPU wakes up, until the thread ends.
                kthread::cond_resched();
                let cpu = unsafe { sched::cpu_id() };
                let t = sched::local_ticks(cpu);
                if ticked != (cpu, t) { ticked = (cpu, t); TICKS.fetch_add(1, Ordering::Relaxed); }
            }
            looks.push(look());
            SPANS.lock().1.append(&mut pauses);
            LOOKS.lock().append(&mut looks);
            STILL.lock().append(&mut still);
        });
        let t1 = now();
        while DONE2.load(Ordering::Acquire) < 4 && now() - t1 < 20_000_000_000 { kthread::msleep(5); }
        let c: [u32; 4] = [CNT[0].load(Ordering::Acquire), CNT[1].load(Ordering::Acquire), CNT[2].load(Ordering::Acquire), CNT[3].load(Ordering::Acquire)];
        let mean = (c[0] as u64 + c[1] as u64 + c[2] as u64 + c[3] as u64) / 4;
        let min = *c.iter().min().unwrap() as u64;
        let (wmax, hmax) = (IOM2.stats().2, IOM2.stats().3);
        if let Some(w) = watch { w.join(); }
        // 200 are due in the 2 s; a paused machine gets fewer, a thread that keeps interrupts masked one.
        let ticks = TICKS.load(Ordering::Acquire);
        t.check(ticks >= 5, &format!("iolock: the thread that looks for pauses lets its CPU tick ({} times)", ticks));
        let (waits, pauses) = core::mem::take(&mut *SPANS.lock());
        let (seen, longest_pause) = (pauses.len(), pauses.iter().map(|p| p.1 - p.0).max().unwrap_or(0));
        // A long wait that no thread has noted (its list was full, or it never came back) counts in full.
        let known = waits.iter().any(|w| w.1 - w.0 >= wmax);
        let own = if wmax < 100_000_000 || !known { wmax } else { pauses::longest(&waits, pauses) };
        // For the report only: what else happened during the longest wait.
        // The looks are due every millisecond: a long gap between two of them says that the observer did not run either.
        let during = match waits.iter().max_by_key(|w| w.1 - w.0).map(|w| {
            let l = LOOKS.lock();
            let gap = l.windows(2).filter(|p| p[1].at > w.0 && p[0].at < w.1).map(|p| p[1].at - p[0].at).max().unwrap_or(0);
            (pauses::meanwhile(*w, &l), l.iter().filter(|k| k.at > w.0 && k.at < w.1).count(), gap)
        }) {
            Some((Some((took, cpus)), looks, gap)) => format!("the others took it {} times during the longest wait, and the host kept cpu0-3 from running for {:?} us; the observer looked {} times in it, {} us apart at most", took, cpus.map(|n| n / 1000), looks, gap / 1000),
            _ => String::from("no wait of 10 ms was seen to its end"),
        };
        let still = match waits.iter().max_by_key(|w| w.1 - w.0) {
            Some(w) => STILL.lock().iter().filter(|s| s.at > w.0 && s.at < w.1).fold(String::new(), |t, s| t + " " + &s.text()),
            None => String::new(),
        };
        t.check(DONE2.load(Ordering::Acquire) == 4 && own < 100_000_000 && min * 10 >= mean && min > 0,
            &format!("iolock: no-gap hammer wait_max {} us, {} us without the host's pauses ({} seen, longest {} us), locked {:?} times per thread, held for {} us at most; {}{}", wmax / 1000, own / 1000, seen, longest_pause / 1000, c, hmax / 1000, during, still));

        // The same judgement of a wait that is this kernel's own: the holder sleeps. Again when the host really paused then,
        // with a longer sleep: pauses that cost a third of the first one are common on a loaded host. The limit stays, so a
        // judgement that takes the holder's sleep for a pause fails every try.
        let blocked = sched::slot::state_code(sched::task::TaskState::Blocked);
        let mut own = 0;
        let mut seen = None;
        for hold_ms in [150, 150, 300, 600, 1200] {
            let held = Arc::new(AtomicBool::new(false));
            let h = held.clone();
            let holder = kthread::spawn("ktest-iom2h", move || { let _g = IOM2.lock(); h.store(true, Ordering::Release); kthread::msleep(hold_ms); });
            let t1 = now();
            while !held.load(Ordering::Acquire) && now() - t1 < 2_000_000_000 { kthread::msleep(1); }
            let done = Arc::new(AtomicBool::new(false));
            let d = done.clone();
            let watch = kthread::spawn("ktest-pause", move || {
                let mut pauses = Vec::with_capacity(2048);
                let mut still = None;
                while !d.load(Ordering::Acquire) && now() - t1 < 20_000_000_000 {
                    // The holder may still be on its way to sleep when the first waiter comes: look again until it is asleep and off its CPU.
                    let asleep = still.as_ref().is_some_and(|s: &Standstill| s.place.is_some_and(|p| p.0 == blocked && p.1 == 0 && p.2 == 0));
                    if !asleep && IOM2.waiters().0 != 0 { still = Some(Standstill::of(&IOM2, 0)); }
                    work_seeing_pauses(40_000, &mut pauses);
                    kthread::cond_resched();
                }
                SPANS.lock().1.append(&mut pauses);
                STILL.lock().extend(still);
            });
            STILL.lock().clear();
            let sleeper = IOM2.owner_pid();
            let a = now();
            drop(IOM2.lock());
            let wait = (a, now());
            done.store(true, Ordering::Release);
            for th in [holder, watch].into_iter().flatten() { th.join(); }
            own = pauses::longest(&[wait], core::mem::take(&mut *SPANS.lock()).1);
            seen = STILL.lock().pop().map(|s| (s, sleeper));
            if own >= 100_000_000 { break; }
        }
        t.check(own >= 100_000_000, &format!("iolock: a wait of {} us for a sleeping holder is over the limit", own / 1000));
        t.check(seen.is_some_and(|(s, pid)| pid != 0 && s.owner == pid && s.place.is_some_and(|p| p.0 == blocked && p.1 == 0 && p.2 == 0)),
            &format!("iolock: the report of a wait names the sleeping holder {}", seen.map_or(String::new(), |(s, _)| s.text())));
    }

    // RwLock: 3 concurrent readers, then a writer that must see none.
    let mut rs = Vec::new();
    for _ in 0..3 {
        let s = st.clone();
        rs.push(kthread::spawn("ktest-rd", move || {
            let g = s.rw.read();
            let n = s.readers_now.fetch_add(1, Ordering::AcqRel) + 1;
            s.readers_max.fetch_max(n, Ordering::AcqRel);
            kthread::msleep(50);
            s.readers_now.fetch_sub(1, Ordering::AcqRel);
            let _ = *g;
        }).unwrap());
    }
    kthread::msleep(10);
    let s = st.clone();
    let w = kthread::spawn("ktest-wr", move || {
        let mut g = s.rw.write();
        s.writer_saw_readers.store(s.readers_now.load(Ordering::Acquire) + 100, Ordering::Release);
        *g += 1;
    }).unwrap();
    for r in &rs { r.join(); }
    w.join();
    t.check(st.readers_max.load(Ordering::Acquire) == 3, &format!("rwlock: readers overlap (max {})", st.readers_max.load(Ordering::Acquire)));
    t.check(st.writer_saw_readers.load(Ordering::Acquire) == 100, "rwlock: writer excluded readers");
    let wv = *st.rw.read();
    let free = st.rw.try_write().is_some();
    t.check(wv == 1 && free, "rwlock: write applied, free afterwards");

    // Semaphore: timeout, then an up() from an IRQ-context timer.
    let a = now();
    let got = st.sem.down_timeout(50_000_000);
    let dt = now() - a;
    t.check(!got && dt >= 50_000_000 && dt < 1_000_000_000, &format!("semaphore: down_timeout(50ms) timed out after {} ms", dt / 1_000_000));
    let tm = HrTimer::new(sem_up_cb, Arc::as_ptr(&st) as usize, TimerMode::Irq);
    let a = now();
    tm.start(30_000_000, 0);
    let got = st.sem.down_timeout(2_000_000_000);
    let dt = now() - a;
    t.check(got && dt >= 30_000_000, &format!("semaphore: up() from IRQ released down() after {} ms", dt / 1_000_000));
    t.check(st.sem_waiters_seen.load(Ordering::Acquire), "semaphore: the waiter was parked (queued) when up() ran");
    st.sem.up(); st.sem.up();
    t.check(st.sem.try_down() && st.sem.try_down() && !st.sem.try_down(), "semaphore: counts");

    // Wait queue: condition set + wake_all from IRQ context, 3 waiters.
    let mut ws = Vec::new();
    for _ in 0..3 {
        let s = st.clone();
        ws.push(kthread::spawn("ktest-wq", move || {
            if s.wq.wait_event_timeout(|| s.flag.load(Ordering::Acquire) == 1, 2_000_000_000) {
                s.woke.fetch_add(1, Ordering::AcqRel);
            }
        }).unwrap());
    }
    kthread::msleep(20);
    t.check(st.wq.has_waiters(), "waitqueue: waiters parked");
    let tm2 = HrTimer::new(wq_set_cb, Arc::as_ptr(&st) as usize, TimerMode::Irq);
    tm2.start(10_000_000, 0);
    for w in &ws { w.join(); }
    t.check(st.woke.load(Ordering::Acquire) == 3, &format!("waitqueue: wake_all from IRQ woke {}", st.woke.load(Ordering::Acquire)));
    let a = now();
    let r = st.wq.wait_event_timeout(|| false, 20_000_000);
    t.check(!r && now() - a >= 20_000_000, "waitqueue: timeout path");

    // Completion.
    let c = Arc::new(KCompletion::new());
    let c2 = c.clone();
    let th = kthread::spawn("ktest-cmp", move || { kthread::msleep(10); c2.complete(); }).unwrap();
    t.check(c.wait_timeout(1_000_000_000), "completion: complete() wakes wait()");
    th.join();
    t.check(!c.wait_timeout(5_000_000), "completion: consumed");
    drop(tm); drop(tm2);
    t
}

// ── kthread ─────────────────────────────────────────────────────────────────

extern "C" fn kt_c_entry(arg: usize) {
    unsafe { (*(arg as *const AtomicU64)).fetch_add(1000, Ordering::AcqRel); }
}

fn t_kthread() -> T {
    let mut t = T::new("kthread");
    let (tasks0, _) = sched::task_census();
    let sum = Arc::new(AtomicU64::new(0));
    let mut ths = Vec::new();
    for i in 1..=16u64 {
        let s = sum.clone();
        match kthread::spawn("ktest-arg", move || { s.fetch_add(i, Ordering::AcqRel); kthread::msleep(5); }) {
            Some(th) => ths.push(th),
            None => t.check(false, "spawn"),
        }
    }
    for th in &ths { t.check(th.join_timeout(2_000_000_000), &format!("join pid {}", th.pid())); }
    t.check(sum.load(Ordering::Acquire) == 136, &format!("16 closures with captured args: sum {}", sum.load(Ordering::Acquire)));
    static CSUM: AtomicU64 = AtomicU64::new(0);
    let pid = sched::kthread::kfacil_kthread_spawn(kt_c_entry, &CSUM as *const AtomicU64 as usize);
    let a = now();
    while CSUM.load(Ordering::Acquire) == 0 && now() - a < 1_000_000_000 { kthread::msleep(1); }
    t.check(pid != 0 && CSUM.load(Ordering::Acquire) == 1000, "C ABI fn+ctx spawn ran");
    let stopper = kthread::spawn("ktest-stop", || { while !kthread::should_stop() { kthread::msleep(2); } }).unwrap();
    kthread::msleep(10);
    t.check(!stopper.finished(), "stoppable thread runs");
    stopper.stop();
    t.check(stopper.finished(), "request_stop + join");
    drop(ths);
    // Exited threads are reaped: the task count returns to where it was.
    let a = now();
    let mut tasks1 = sched::task_census().0;
    while tasks1 > tasks0 && now() - a < 2_000_000_000 { kthread::msleep(10); tasks1 = sched::task_census().0; }
    t.check(tasks1 <= tasks0, &format!("exited kthreads reaped (tasks {} -> {})", tasks0, tasks1));
    // Console lines written in pieces by four threads that sleep between the pieces stay whole.
    let ths: Vec<_> = (0..4u64).filter_map(|i| kthread::spawn("ktest-line", move || for j in 0..5u64 {
        sched::conline::puts("[KTEST-LINE] "); sched::conline::dec(i);
        kthread::msleep(2);
        sched::conline::puts(" x "); sched::conline::dec(j);
        kthread::msleep(2);
        sched::conline::puts(" end\n");
    })).collect();
    for th in &ths { th.join_timeout(2_000_000_000); }
    let mut log = Vec::new();
    let read = crate::klog::tail_chunks(32 << 10, &mut |c| { if log.try_reserve(c.len()).is_err() { return false; } log.extend_from_slice(c); true });
    let log = String::from_utf8_lossy(&log);
    let whole = (0..20u64).filter(|n| { let l = format!("[KTEST-LINE] {} x {} end", n / 5, n % 5); log.lines().any(|x| x.ends_with(l.as_str())) }).count();
    t.check(read && whole == 20, &format!("console lines written in pieces stay whole ({} of 20)", whole));
    let a = now();
    kthread::msleep(25);
    let dt = now() - a;
    t.check(dt >= 25_000_000 && dt < 500_000_000, &format!("msleep(25) slept {} us", dt / 1000));
    t
}

// ── sleepstress ─────────────────────────────────────────────────────────────

/// Timed sleepers loop `msleep` on several threads; the test thread watches (busy-waiting, so
/// the watchdog itself never depends on a timed sleep) that every sleeper keeps making progress
/// and reports the stuck one with its scheduler state.
fn t_sleepstress() -> T {
    let mut t = T::new("sleepstress");
    const N: usize = 6;
    let stop = Arc::new(AtomicBool::new(false));
    let ctr: Arc<Vec<AtomicU64>> = Arc::new((0..N).map(|_| AtomicU64::new(0)).collect());
    let mut ths = Vec::new();
    for i in 0..N {
        let (st, c) = (stop.clone(), ctr.clone());
        match kthread::spawn("ktest-sleeper", move || {
            while !st.load(Ordering::Acquire) {
                kthread::msleep(1 + (i as u64 % 3) * 3);
                c[i].fetch_add(1, Ordering::AcqRel);
            }
        }) { Some(th) => ths.push(th), None => t.check(false, "spawn") }
    }
    say!("sleepstress: spawned {}", ths.len());
    let start = now();
    let mut last = [0u64; N];
    let mut last_t = [start; N];
    let mut stuck = 0;
    while now() - start < 2_000_000_000 {
        // Busy-wait without holding IRQs masked (a kthread runs masked): the tick watchdog must keep seeing ticks.
        let t0 = now();
        while now() - t0 < 20_000_000 { kthread::cond_resched(); core::hint::spin_loop(); }
        if (now() - start) / 1_000_000_000 != (now() - start - 20_000_000) / 1_000_000_000 { say!("sleepstress: t+{}s counters {:?}", (now() - start) / 1_000_000_000, ctr.iter().map(|c| c.load(Ordering::Acquire)).collect::<Vec<_>>()); }
        for i in 0..ths.len() {
            let v = ctr[i].load(Ordering::Acquire);
            if v != last[i] { last[i] = v; last_t[i] = now(); }
            else if now() - last_t[i] > 500_000_000 {
                stuck += 1;
                let b = sched::task_brief(ths[i].pid());
                say!("sleepstress: STUCK sleeper {} pid {} after {} sleeps, state {:?} blocked_on {:x?} cpu {:?}", i, ths[i].pid(), v,
                     b.as_ref().map(|b| b.state as char), b.as_ref().and_then(|b| b.blocked_on), b.as_ref().and_then(|b| b.on_cpu));
                last_t[i] = u64::MAX / 2;
            }
        }
    }
    t.check(stuck == 0, &format!("no sleeper stalled ({} stuck)", stuck));
    stop.store(true, Ordering::Release);
    for th in &ths { if !th.join_timeout(1_000_000_000) { say!("sleepstress: pid {} did not exit", th.pid()); } }
    sleep_beside_masked(&mut t);
    t
}

/// A thread on CPU 1 sleeps 1 ms at a time while CPU 0 runs with interrupts masked: its sleeps must end without CPU 0. The two
/// timers have to fire together for the deadline to be left to CPU 0, so it is tried many times, with the sleeps shifted.
fn sleep_beside_masked(t: &mut T) {
    const TRIES: u64 = 2000;
    const LIMIT_NS: u64 = 200_000_000;
    if sched::active_cpu_count() < 2 { say!("sleepstress: one CPU, no sleeper beside a masked one"); return; }
    fn move_to(cpu: usize) -> bool {
        let _ = sched::cred::sched_setaffinity(0, Some(1 << cpu));
        for _ in 0..500 { if unsafe { sched::cpu_id() } as usize == cpu { return true; } kthread::msleep(2); }
        false
    }
    let woken = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicU32::new(0)); // 1: end, 2: the sleeper did not get to its CPU
    let (w, s) = (woken.clone(), stop.clone());
    let Some(th) = kthread::spawn("ktest-sleeper1", move || {
        if !move_to(1) { s.store(2, Ordering::Release); }
        while s.load(Ordering::Acquire) == 0 { kthread::msleep(1); w.fetch_add(1, Ordering::AcqRel); }
    }) else { t.check(false, "spawn"); return };
    let there = move_to(0);
    while woken.load(Ordering::Acquire) == 0 && stop.load(Ordering::Acquire) == 0 { kthread::msleep(1); }
    let apart = there && stop.load(Ordering::Acquire) == 0;
    t.check(apart, "a sleeper on CPU 1, the test on CPU 0");
    let (mut stuck, mut longest) = (0, 0);
    for i in 0..if apart { TRIES } else { 0 } {
        kthread::sleep_ns(1_000_000 + i % 50 * 10_000);
        let (before, t0) = (woken.load(Ordering::Acquire), now());
        // Kernel threads run with interrupts masked.
        while woken.load(Ordering::Acquire) == before && now() - t0 < LIMIT_NS { mm::paging::tlb_service_pending(); core::hint::spin_loop(); }
        longest = longest.max(now() - t0);
        if woken.load(Ordering::Acquire) == before { stuck += 1; if stuck == 5 { break; } }
    }
    t.check(stuck == 0, &format!("a sleeper on CPU 1 wakes while CPU 0 has interrupts masked ({} stuck, longest {} us)", stuck, longest / 1000));
    stop.store(1, Ordering::Release);
    th.join();
    let _ = sched::cred::sched_setaffinity(0, Some(u64::MAX));
}

// ── homewake: a task woken on its own busy CPU does not wait for a long run it has behind it ────────────────────────
// Opt-in (`ktest=homewake`). Two threads share CPU 1. One runs for 200 ms without a switch, as a long stretch inside the kernel
// does, sleeps for a millisecond and is woken while the other one runs: its virtual time is then five slices ahead. In every
// second round the other thread gives it back that lead as soon as it is queued, which is what a wake-up without a limit does,
// so one boot shows both waits.
fn t_homewake() -> T {
    use sched::{cpuq, slot::SCHED, task::Task};
    const CPU: usize = 1;
    const ROUNDS: usize = 10;
    const RUN_NS: u64 = 200_000_000;
    const SLEEP_NS: u64 = 1_000_000;
    const RLX: Ordering = Ordering::Relaxed;
    /// What the two threads tell each other. `round`: 0 = none, n = the sleeper sleeps in round n.
    #[derive(Default)]
    struct Shared { slot: AtomicUsize, round: AtomicUsize, up: AtomicU32, stop: AtomicBool, before: [AtomicU64; ROUNDS], lead: [AtomicU64; ROUNDS], wait: [AtomicU64; ROUNDS] }
    fn move_to(cpu: usize) -> bool {
        let _ = sched::cred::sched_setaffinity(0, Some(1 << cpu));
        for _ in 0..500 { if unsafe { sched::cpu_id() } as usize == cpu { return true; } kthread::msleep(2); }
        false
    }
    let mut t = T::new("homewake");
    if sched::active_cpu_count() < 2 { t.skip("one CPU"); return t; }
    let sh = Arc::new(Shared::default());

    let s = sh.clone();
    let Some(busy) = kthread::spawn("ktest-busy", move || {
        if move_to(CPU) { s.up.fetch_add(1, Ordering::AcqRel); }
        // The last round seen to its wake-up, and the virtual time the sleeper went to sleep with.
        let (mut done, mut went) = (0, 0);
        while !s.stop.load(Ordering::Acquire) {
            kthread::cond_resched();
            let n = s.round.load(Ordering::Acquire);
            if n != 0 && n != done {
                // This thread has the CPU, so the sleeper is off it and nobody picks from this queue meanwhile.
                let o = &SCHED[s.slot.load(RLX)];
                let floor = cpuq::MIN_VR[CPU].load(RLX);
                let vr = o.vr.load(RLX);
                if o.on_rq.load(RLX) as usize == CPU + 1 {
                    s.lead[n - 1].store(vr.saturating_sub(floor).max(1), RLX);
                    if n % 2 == 0 && went != 0 {
                        let old = went.max(floor);
                        o.vr.store(old, RLX);
                        o.vd.store(old + Task::slice_vt(o.weight.load(RLX).max(1)), RLX);
                    }
                    (done, went) = (n, 0);
                } else if o.on_cpu.load(RLX) == 0 {
                    went = vr;
                    s.before[n - 1].store(vr.saturating_sub(floor), RLX);
                }
            }
            kthread::udelay(20);
        }
    }) else { t.check(false, "spawn"); return t };

    let s = sh.clone();
    let sleeper = kthread::spawn("ktest-sleeper", move || {
        if !move_to(CPU) { return; }
        let pid = sched::current_pid();
        let Some(me) = (0..mm::tasktab::cap()).find(|&i| SCHED[i].m_pid.load(RLX) == pid && SCHED[i].on_cpu.load(RLX) as usize == CPU + 1) else { return };
        s.slot.store(me, RLX);
        s.up.fetch_add(1, Ordering::AcqRel);
        while s.up.load(Ordering::Acquire) < 2 && !s.stop.load(Ordering::Acquire) { kthread::msleep(1); }
        for n in 1..=ROUNDS {
            if s.stop.load(Ordering::Acquire) { break; }
            let t0 = now();
            // Interrupts are let in, a switch is not.
            while now() - t0 < RUN_NS { kthread::masked_poll_point(); core::hint::spin_loop(); }
            s.round.store(n, Ordering::Release);
            let due = now() + SLEEP_NS;
            kthread::sleep_until(due);
            s.wait[n - 1].store(now().saturating_sub(due).max(1), RLX);
            s.round.store(0, Ordering::Release);
        }
        s.stop.store(true, Ordering::Release);
    });
    let t0 = now();
    while sleeper.is_some() && !sh.stop.load(Ordering::Acquire) && now() - t0 < 20_000_000_000 { kthread::msleep(10); }
    let ended = sh.stop.swap(true, Ordering::AcqRel);
    let slot = &SCHED[sh.slot.load(RLX)];
    let slice = Task::slice_vt(slot.weight.load(RLX).max(1));
    if let Some(h) = sleeper { h.join(); }
    busy.join();
    t.check(ended && sh.up.load(Ordering::Acquire) == 2, "two threads on one CPU, all rounds made");

    // A round counts when the state was there: a lead of over two slices when it went to sleep, and the wake-up was seen.
    let (mut most, mut limited, mut unlimited) = (0, Vec::new(), Vec::new());
    for i in 0..ROUNDS {
        let (before, lead, wait) = (sh.before[i].load(RLX), sh.lead[i].load(RLX), sh.wait[i].load(RLX) / 1000);
        let built = before > 2 * slice && lead != 0 && wait != 0;
        say!("homewake: round {}{}: lead {} before the wake-up, {} after it (slice {}), waited {} us{}", i + 1,
            if i % 2 == 1 { " (lead given back)" } else { "" }, before, lead, slice, wait, if built { "" } else { ", not counted" });
        if !built { continue; }
        most = most.max(lead);
        if i % 2 == 1 { unlimited.push(wait); } else { limited.push(wait); }
    }
    t.check(limited.len() >= 2 && unlimited.len() >= 2, &format!("the state was built in {} and {} rounds", limited.len(), unlimited.len()));
    t.check(most <= slice, &format!("a task woken on its own CPU is one slice ahead at most ({} of {})", most, slice));
    // The shortest waits: other tasks of the boot can only make one longer.
    let (a, b) = (limited.iter().min().copied().unwrap_or(0), unlimited.iter().min().copied().unwrap_or(0));
    t.check(a + 15_000 < b, &format!("it gets the CPU sooner than with the whole lead (shortest wait {} us, {} us with it)", a, b));
    t
}

// ── bootsleep ───────────────────────────────────────────────────────────────

/// One thread sleeps 100 ms at a time while the system boots. It is alone, so that no other test thread has a timer of its own that
/// would hide a missed one. A wake-up 20 ms late or more is reported with what tells the causes apart: when the thread was made
/// ready and how long it then waited for a CPU, how long the host kept each CPU from running, and how many timer ticks each took.
/// Judged is only what the host's steal time does not explain.
fn t_bootsleep() -> T {
    const SLEEPS: usize = 80;
    const LATE_NS: u64 = 20_000_000;
    let mut t = T::new("bootsleep");
    let steal = || -> [u64; 4] { core::array::from_fn(sched::cpu_steal_ns) };
    let ticks = || -> [u32; 4] { core::array::from_fn(sched::local_ticks) };
    let me = sched::current_pid();
    let ready_at = || (0..mm::tasktab::cap()).map(|i| &sched::slot::SCHED[i])
        .find(|s| s.m_pid.load(Ordering::Relaxed) == me && s.state.load(Ordering::Relaxed) != 0).map_or(0, |s| s.ready_since.load(Ordering::Relaxed));
    let (mut late, mut unexplained, mut worst) = (0, 0, 0);
    for i in 0..SLEEPS {
        let (s0, k0) = (steal(), ticks());
        let due = now() + 100_000_000;
        kthread::sleep_until(due);
        let woke = now();
        let (ready, s1, k1) = (ready_at(), steal(), ticks());
        let by = woke.saturating_sub(due);
        worst = worst.max(by);
        if by < LATE_NS { continue; }
        late += 1;
        let stolen: [u64; 4] = core::array::from_fn(|c| s1[c].saturating_sub(s0[c]));
        let left = by.saturating_sub(stolen.iter().copied().max().unwrap_or(0));
        if left >= LATE_NS { unexplained += 1; }
        say!("bootsleep: LATE sleep {} at {} ms: {} us late, made ready {} us after it was due, then {} us without a CPU; host kept cpu0-3 from running {:?} us, their ticks {:?}",
            i, due / 1_000_000, by / 1000, ready.saturating_sub(due) / 1000, woke.saturating_sub(ready.max(due)) / 1000,
            stolen.map(|n| n / 1000), core::array::from_fn::<u32, 4, _>(|c| k1[c].wrapping_sub(k0[c])));
    }
    sched::wedge::for_each_late_tick(|cpu, l| say!("bootsleep: late tick of cpu {}: {} ms, at {} ms, pid {}, idle {}, pc {:#x}, stolen {:?} ms", cpu, l.gap_ms, l.at_ms, l.pid, l.idle, l.pc, l.stolen_ms));
    t.check(unexplained == 0, &format!("sleeps of 100 ms during the boot end in time ({} of {} were 20 ms late or more, {} of them not by the host's steal time; the worst {} us)",
        late, SLEEPS, unexplained, worst / 1000));
    t
}

// ── workqueue ───────────────────────────────────────────────────────────────

static WQ_IRQ_RAN: AtomicU32 = AtomicU32::new(0);
extern "C" fn wq_irq_fn(_c: usize) {
    let mut v = 1;
    if !irqctx::in_irq() && irqctx::can_sleep() { v |= 2; }
    if sched::workqueue::system().map(|q| q.worker_pid()) == Some(sched::current_pid()) { v |= 4; }
    kthread::msleep(1); // work may sleep
    WQ_IRQ_RAN.store(v, Ordering::Release);
}
static WQ_IRQ_WORK: sched::workqueue::Work = sched::workqueue::Work::new(wq_irq_fn, 0);
static WQ_QUEUED_FROM_IRQ: AtomicU32 = AtomicU32::new(0);
extern "C" fn wq_irq_timer(_c: usize) {
    let ok = sched::workqueue::queue_work(&WQ_IRQ_WORK);
    WQ_QUEUED_FROM_IRQ.store(if ok { 1 } else { 2 }, Ordering::Release);
}
static WQ_BLOCK: AtomicBool = AtomicBool::new(false);
extern "C" fn wq_block_fn(_c: usize) { while WQ_BLOCK.load(Ordering::Acquire) { kthread::msleep(1); } }
static WQ_BLOCKER: sched::workqueue::Work = sched::workqueue::Work::new(wq_block_fn, 0);
static WQ_NOP_RAN: AtomicU32 = AtomicU32::new(0);
extern "C" fn wq_nop_fn(_c: usize) { WQ_NOP_RAN.fetch_add(1, Ordering::AcqRel); }
static WQ_NOP: sched::workqueue::Work = sched::workqueue::Work::new(wq_nop_fn, 0);

fn t_workqueue() -> T {
    let mut t = T::new("workqueue");
    let q = match sched::workqueue::system() { Some(q) => q, None => { t.check(false, "system workqueue exists"); return t; } };
    let order = Arc::new(KSpinLock::new(Vec::new()));
    for i in 0..100u32 {
        let o = order.clone();
        q.queue_fn(move || o.lock().push(i));
    }
    q.flush();
    let v = order.lock().clone();
    t.check(v.len() == 100 && v.iter().enumerate().all(|(i, &x)| x == i as u32), &format!("100 closures ran in FIFO order before flush returned ({})", v.len()));
    let tm = HrTimer::new(wq_irq_timer, 0, TimerMode::Irq);
    tm.start(5_000_000, 0);
    let a = now();
    while WQ_IRQ_RAN.load(Ordering::Acquire) == 0 && now() - a < 2_000_000_000 { kthread::msleep(2); }
    t.check(WQ_QUEUED_FROM_IRQ.load(Ordering::Acquire) == 1, "queue_work from IRQ context accepted");
    t.check(WQ_IRQ_RAN.load(Ordering::Acquire) == 7, &format!("work ran in the worker thread, task context, could sleep (flags {})", WQ_IRQ_RAN.load(Ordering::Acquire)));
    // Pending semantics + cancel, with the worker held busy.
    WQ_BLOCK.store(true, Ordering::Release);
    q.queue(&WQ_BLOCKER);
    kthread::msleep(5);
    let first = q.queue(&WQ_NOP);
    let second = q.queue(&WQ_NOP);
    t.check(first && !second, "re-queueing a pending item is refused");
    t.check(q.cancel(&WQ_NOP) && !WQ_NOP.is_pending(), "cancel removes a pending item");
    WQ_BLOCK.store(false, Ordering::Release);
    q.flush();
    t.check(WQ_NOP_RAN.load(Ordering::Acquire) == 0, "cancelled item never ran");
    // A private queue: create, use, destroy.
    match sched::workqueue::WorkQueue::new("ktest-wq") {
        Some(pq) => {
            let n = Arc::new(AtomicU32::new(0));
            for _ in 0..10 { let n2 = n.clone(); pq.queue_fn(move || { n2.fetch_add(1, Ordering::AcqRel); }); }
            pq.flush();
            // Items that do not sleep, one after the other for 300 ms: 30 ticks are due, one or two show without a window between them.
            let seen = Arc::new(KSpinLock::new(((usize::MAX, 0), 0u32)));
            for _ in 0..60 {
                let s = seen.clone();
                pq.queue_fn(move || {
                    kthread::udelay(5000);
                    let cpu = unsafe { sched::cpu_id() };
                    let at = (cpu, sched::local_ticks(cpu));
                    let mut l = s.lock();
                    if l.0 != at { *l = (at, l.1 + 1); }
                });
            }
            pq.destroy();
            let ticks = seen.lock().1;
            t.check(ticks >= 5, &format!("a busy queue lets its CPU tick ({} times)", ticks));
            t.check(n.load(Ordering::Acquire) == 10, "private queue ran its items and shut down");
            t.check(!pq.queue_fn(|| {}), "destroyed queue refuses work");
        }
        None => t.check(false, "WorkQueue::new"),
    }
    t
}

// ── hrtimer ─────────────────────────────────────────────────────────────────

struct HrState { fired_at: AtomicU64, count: AtomicU32, task_ctx: AtomicU32 }
extern "C" fn hr_once(ctx: usize) {
    let s = unsafe { &*(ctx as *const HrState) };
    s.fired_at.store(now(), Ordering::Release);
    s.count.fetch_add(1, Ordering::AcqRel);
}
extern "C" fn hr_worker(ctx: usize) {
    let s = unsafe { &*(ctx as *const HrState) };
    if !irqctx::in_irq() && irqctx::can_sleep() { s.task_ctx.store(1, Ordering::Release); }
    s.count.fetch_add(1, Ordering::AcqRel);
}

fn t_hrtimer() -> T {
    let mut t = T::new("hrtimer");
    // What a clock reading costs in the kernel, best of five runs (info).
    let cost = |get: fn() -> u64| (0..5).map(|_| {
        let t0 = sched::monotonic_raw_ns();
        for _ in 0..50_000 { core::hint::black_box(get()); }
        (sched::monotonic_raw_ns() - t0) * 10 / 50_000
    }).min().unwrap_or(0);
    let (m, r) = (cost(sched::monotonic_ns), cost(sched::monotonic_raw_ns));
    say!("CLOCKCOST ns: monotonic_ns={}.{} monotonic_raw_ns={}.{}", m / 10, m % 10, r / 10, r % 10);
    let s = Arc::new(HrState { fired_at: AtomicU64::new(0), count: AtomicU32::new(0), task_ctx: AtomicU32::new(0) });
    let ctx = Arc::as_ptr(&s) as usize;
    let mut late = Vec::new();
    for delay_ms in [2u64, 7, 20] {
        s.fired_at.store(0, Ordering::Release);
        let tm = HrTimer::new(hr_once, ctx, TimerMode::Irq);
        let start = now();
        let exp = start + delay_ms * 1_000_000;
        tm.start_at(exp, 0);
        while s.fired_at.load(Ordering::Acquire) == 0 && now() - start < 1_000_000_000 { kthread::msleep(1); }
        let f = s.fired_at.load(Ordering::Acquire);
        t.check(f >= exp, &format!("one-shot {} ms fired not early", delay_ms));
        late.push(f.saturating_sub(exp) / 1000);
        t.check(!tm.is_armed(), "one-shot disarmed after firing");
    }
    say!("hrtimer: one-shot lateness us: {:?}", late);
    t.check(late.iter().all(|&l| l < 15_000), "one-shot lateness under 15 ms (one tick)");
    s.count.store(0, Ordering::Release);
    let p = HrTimer::new(hr_once, ctx, TimerMode::Irq);
    p.start(10_000_000, 10_000_000);
    kthread::msleep(205);
    p.cancel_sync();
    let n = s.count.load(Ordering::Acquire);
    t.check((15..=22).contains(&n), &format!("periodic 10 ms over 205 ms fired {} times", n));
    kthread::msleep(30);
    t.check(s.count.load(Ordering::Acquire) == n, "nothing fires after cancel");
    s.count.store(0, Ordering::Release);
    let c = HrTimer::new(hr_once, ctx, TimerMode::Irq);
    c.start(30_000_000, 0);
    kthread::msleep(5);
    t.check(c.cancel(), "cancel of an armed timer returns true");
    kthread::msleep(40);
    t.check(s.count.load(Ordering::Acquire) == 0, "cancelled one-shot never fired");
    s.count.store(0, Ordering::Release);
    let w = HrTimer::new(hr_worker, ctx, TimerMode::Worker);
    w.start(5_000_000, 0);
    let a = now();
    while s.count.load(Ordering::Acquire) == 0 && now() - a < 1_000_000_000 { kthread::msleep(2); }
    t.check(s.task_ctx.load(Ordering::Acquire) == 1, "worker-mode callback ran in task context");
    t
}

// ── atomic pool ─────────────────────────────────────────────────────────────

static AP_PTR: AtomicUsize = AtomicUsize::new(0);
static AP_OWNED: AtomicU32 = AtomicU32::new(0);
extern "C" fn ap_cb(_c: usize) {
    let b = alloc::boxed::Box::new([7u8; 200]);
    let v: Vec<u32> = (0..64).collect();
    let ok = mm::atomic_pool::owns(&*b as *const [u8; 200] as *mut u8) && mm::atomic_pool::owns(v.as_ptr() as *mut u8);
    AP_OWNED.store(if ok { 1 } else { 2 }, Ordering::Release);
    AP_PTR.store(alloc::boxed::Box::into_raw(b) as usize, Ordering::Release);
    drop(v); // freed back to the pool from IRQ context
}

fn census() -> Vec<(usize, u32, usize)> {
    let mut v = Vec::new();
    mm::atomic_pool::census(&mut |a, b, c| v.push((a, b, c)));
    v
}

fn t_atomicpool() -> T {
    let mut t = T::new("atomicpool");
    let c0 = census();
    t.check(!c0.is_empty() && c0.iter().all(|&(_, f, n)| f as usize <= n), "pool initialised");
    let tm = HrTimer::new(ap_cb, 0, TimerMode::Irq);
    tm.start(2_000_000, 0);
    let a = now();
    while AP_OWNED.load(Ordering::Acquire) == 0 && now() - a < 1_000_000_000 { kthread::msleep(1); }
    t.check(AP_OWNED.load(Ordering::Acquire) == 1, "Box/Vec allocated in IRQ context come from the atomic pool");
    let p = AP_PTR.swap(0, Ordering::AcqRel);
    if p != 0 {
        let b = unsafe { alloc::boxed::Box::from_raw(p as *mut [u8; 200]) };
        t.check(b.iter().all(|&x| x == 7), "IRQ allocation intact in task context");
        drop(b); // global dealloc routes a pool pointer back to the pool
    }
    let c1 = census();
    t.check(c1 == c0, "everything returned to the pool");
    let mut got = Vec::new();
    while let Some(p) = mm::atomic_pool::alloc(4096, 4096) { got.push(p); if got.len() > 64 { break; } }
    t.check(got.len() == 12, &format!("4 KiB class exhausts after its 12 objects ({})", got.len()));
    t.check(got.iter().all(|&p| p as usize % 4096 == 0), "objects naturally aligned");
    let k = mm::atomic_pool::kfacil_kmalloc(4000, 1);
    t.check(!k.is_null(), "atomic kmalloc falls back to a free slab when the pool class is empty");
    unsafe { mm::atomic_pool::kfacil_kfree(k); }
    for p in got { mm::atomic_pool::free(p); }
    t.check(census() == c0, "census back to full");
    let k = mm::atomic_pool::kfacil_kmalloc(100, 1);
    t.check(!k.is_null() && mm::atomic_pool::owns(unsafe { k.sub(16) }), "atomic kmalloc served from the pool");
    unsafe { mm::atomic_pool::kfacil_kfree(k); }
    t
}

// ── kva ─────────────────────────────────────────────────────────────────────

fn t_kmodwin() -> T {
    use mm::kmodwin::{self, Perm};
    let mut t = T::new("kmodwin");
    if !crate::kmod::window_ok() { t.check(false, "module window initialised"); return t; }
    let pp0 = kmodwin::present_pages(); // autoloaded modules (KMOD_TEST builds) already hold pages: count deltas
    // KMOD_TEST builds autoload kmodtest/kmodbad into the two top slots: step down to the first free one.
    let mut base = kmodwin::BASE + kmodwin::TEST_SLOT_OFF;
    for _ in 0..8 {
        if kmodwin::reserve(base, kmodwin::SLOT_ALIGN) { kmodwin::release(base, kmodwin::SLOT_ALIGN); break; }
        base -= kmodwin::SLOT_ALIGN;
    }
    t.check(kmodwin::reserve(base, kmodwin::SLOT_ALIGN), "reserve test slot");
    t.check(!kmodwin::reserve(base, kmodwin::SLOT_ALIGN), "double reserve refused");
    t.check(!kmodwin::reserve(base + 1, 4096), "unaligned reserve refused");
    let (rw, rx) = (mm::buddy::alloc(0).unwrap(), mm::buddy::alloc(0).unwrap());
    let (va_rw, va_rx) = (base, base + 4096);
    let root = mm::paging::get_kernel_root();
    unsafe {
        t.check(kmodwin::map(va_rw, rw, Perm::RW), "map RW");
        (va_rw as *mut u64).write_volatile(0xC0DE_F00D_1234_5678);
        let hh = mm::phys_to_virt(rw) as *const u64;
        t.check(hh.read_volatile() == 0xC0DE_F00D_1234_5678, "write through window visible via HHDM");
        (mm::phys_to_virt(rw) as *mut u64).add(1).write_volatile(0x55AA);
        t.check((va_rw as *const u64).add(1).read_volatile() == 0x55AA, "HHDM write visible through window");
        t.check(!kmodwin::map(va_rw, rw, Perm::RW), "double map refused");
        t.check(kmodwin::map(va_rx, rx, Perm::RX), "map RX");
    }
    let p = mm::paging::leaf_pte(root, va_rx);
    #[cfg(target_arch = "x86_64")]
    t.check(p & 1 != 0 && p & 2 == 0 && p & 4 == 0 && p >> 63 == 0, "RX PTE: present, no W, no U, NX clear");
    #[cfg(target_arch = "aarch64")]
    t.check(p & 1 != 0 && p & (1 << 7) != 0 && p & (1 << 6) == 0 && p & (1 << 54) != 0 && p & (1 << 53) == 0,
        "RX PTE: valid, read-only, kernel-only, UXN=1, PXN=0");
    let pw = mm::paging::leaf_pte(root, va_rw);
    #[cfg(target_arch = "x86_64")]
    t.check(pw & 2 != 0 && pw >> 63 == 1, "RW PTE: W set, NX set");
    #[cfg(target_arch = "aarch64")]
    t.check(pw & (1 << 7) == 0 && pw & (1 << 53) != 0 && pw & (1 << 54) != 0, "RW PTE: writable, PXN+UXN");
    t.check(kmodwin::present_pages() == pp0 + 2, "present_pages counts both");
    unsafe { kmodwin::unmap(va_rw, 2); }
    t.check(kmodwin::present_pages() == pp0, "present_pages back to start after unmap");
    kmodwin::release(base, kmodwin::SLOT_ALIGN);
    t.check(kmodwin::reserve(base, kmodwin::SLOT_ALIGN), "slot reusable after release");
    kmodwin::release(base, kmodwin::SLOT_ALIGN);
    mm::buddy::free(rw, 0); mm::buddy::free(rx, 0);
    t
}

// ── kvalow: kva page-table allocation under memory pressure while an unmap is parked ───────────────────
// Opt-in (`ktest=kvalow`). `map_frames` used to hold the kva lock across `map_page`; a new page table then
// goes through `buddy::alloc_user`, which with free memory below the reserve drains the parked unmaps and takes
// the same lock: a self-deadlock. The old code hangs here (the harness times out); the fixed code returns.
fn t_kvalow() -> T {
    use mm::kva::{self, CacheMode};
    let mut t = T::new("kvalow");
    let base = kva::parked_frames();
    let probe = mm::buddy::alloc(0).unwrap();
    kva::set_force_unacked(true);
    let ok = kva::vmap(&[probe as u64], CacheMode::WriteBack).map_or(false, |v| kva::unmap_and_free(v, &[(probe, 0)]));
    kva::set_force_unacked(false);
    t.check(ok && kva::parked_frames() == base + 1, "an unmap is parked");
    // Every drain finds the entry still pending (it takes the lock like a real one), so it stays parked.
    kva::set_hold_parked(true);
    let res = mm::buddy::reserve_pages();
    let t_sq = now();
    let mut grabbed = 0usize;
    let mut head = 0usize; // intrusive list through the grabbed blocks: no heap use while squeezed
    // The boot goes on beside the test and the number of free pages moves (memory given back by others, per-CPU
    // lists refilled between the parts of the sum): one more look after the last block can read high. Take what came
    // back and look again; the look that counts is the last one before the ioremap.
    let (mut free, mut rounds) = (0, 0);
    while rounds < 16 {
        rounds += 1;
        for order in [9usize, 0] {
            while mm::buddy::free_pages() > res + if order == 0 { 0 } else { 2048 } {
                let Some(p) = mm::buddy::alloc(order) else { break };
                grabbed += 1;
                if grabbed % 128 == 0 { kthread::msleep(1); } // threads run with IRQs masked: let the tick through
                let hv = mm::phys_to_virt(p) as *mut usize;
                unsafe { hv.write(head); hv.add(1).write(order); }
                head = p;
            }
        }
        free = mm::buddy::free_pages();
        if free <= res + 1 { break; }
    }
    let low = free <= res + 1;
    let ms_sq = (now() - t_sq) / 1_000_000;
    let t_io = now();
    // 160 MiB: larger than any reusable range, so it needs fresh page tables (alloc_user under pressure).
    let big = kva::ioremap(0x1000_0000, 40_000 * 4096, CacheMode::Uncached);
    let ms_io = (now() - t_io) / 1_000_000;
    let t_rel = now();
    while head != 0 {
        let hv = mm::phys_to_virt(head) as *const usize;
        let (next, order) = unsafe { (hv.read(), hv.add(1).read()) };
        mm::buddy::free(head, order);
        head = next;
    }
    kva::set_hold_parked(false);
    let ms_rel = (now() - t_rel) / 1_000_000;
    t.check(low, &format!("free memory squeezed to the reserve (free {} pages, reserve {}, round {}, squeeze {} ms, ioremap {} ms, release {} ms)", free, res, rounds, ms_sq, ms_io, ms_rel));
    t.check(true, &format!("ioremap under memory pressure returned ({})", if big.is_some() { "mapped" } else { "refused" }));
    if let Some(b) = big { kva::iounmap(b); }
    kva::drain(true);
    t.check(kva::parked_frames() == base, "the parked unmap is released by the drain");
    t
}

// ── lateflush: user pages that wait for a late TLB flush are collected before memory is refused ─────────────────────
// Opt-in (`ktest=lateflush`). Memory is squeezed to the reserve while an unmap of 1024 pages is queued; then the flush is complete
// and a request collects the pages itself, or meets another CPU that has just taken them and has not freed them yet.
fn t_lateflush() -> T {
    let mut t = T::new("lateflush");
    lateflush_round(&mut t, None);
    if sched::active_cpu_count() < 2 { say!("lateflush: one CPU, no second round"); return t; }
    // The other CPU: it waits for the word, then takes what is queued.
    let go = Arc::new(AtomicU32::new(0)); // 1: the thread is on its CPU, 2: collect, 3: end
    let g2 = go.clone();
    fn move_to(cpu: usize) -> bool {
        let _ = sched::cred::sched_setaffinity(0, Some(1 << cpu));
        for _ in 0..500 { if unsafe { sched::cpu_id() } as usize == cpu { return true; } kthread::msleep(2); }
        false
    }
    let th = kthread::spawn("ktest-lateflush", move || {
        g2.store(if move_to(1) { 1 } else { 3 }, Ordering::Release);
        // One drain for each round that asks (a round is repeated when the boot took the memory meanwhile).
        loop {
            while g2.load(Ordering::Acquire) == 1 { kthread::msleep(1); }
            if g2.load(Ordering::Acquire) != 2 { break; }
            mm::vmm::drain_deferred_pages(false);
            if g2.compare_exchange(2, 1, Ordering::AcqRel, Ordering::Acquire).is_err() { break; }
        }
    });
    let Some(th) = th else { t.check(false, "spawn"); return t };
    while go.load(Ordering::Acquire) == 0 { kthread::msleep(1); }
    let apart = go.load(Ordering::Acquire) == 1 && move_to(0);
    t.check(apart, "the two threads run on different CPUs");
    if apart { lateflush_round(&mut t, Some(&go)); }
    let _ = sched::cred::sched_setaffinity(0, Some(u64::MAX));
    // Without a second round the thread still waits for the word.
    let t0 = now();
    while go.compare_exchange(1, 3, Ordering::AcqRel, Ordering::Acquire).is_err() && go.load(Ordering::Acquire) != 3 && now() - t0 < 5_000_000_000 { kthread::msleep(1); }
    go.store(3, Ordering::Release);
    th.join();
    t
}

/// What one round of [`lateflush_once`] saw. `free` and `limit`: free pages and the reserve below which a user page is refused, when the last request was answered.
struct LateRes { refused: bool, held: bool, taken: bool, got: bool, rest: bool, ms: u64, free: usize, limit: usize }

/// `other`: the word for the thread that takes the pages, which frees them only when somebody waits for them.
/// Kernel allocations of the boot (a driver that starts in the same milliseconds) can take the pages that come back, and then
/// the last request is refused for a reason that is not the one tested. That is told apart by the numbers (nothing queued any
/// more, free pages not above the limit) and the round is made again, up to three times; a refusal with free pages above the
/// limit, or with pages still queued, is a failure at once.
fn lateflush_round(t: &mut T, other: Option<&AtomicU32>) {
    // Let the boot settle first: free pages that change by more than 256 between two looks 20 ms apart are not quiet yet.
    let t0 = now();
    let mut last = mm::buddy::free_pages();
    let mut quiet = 0;
    while quiet < 5 && now() - t0 < 3_000_000_000 {
        kthread::msleep(20);
        let f = mm::buddy::free_pages();
        quiet = if f.abs_diff(last) <= 256 { quiet + 1 } else { 0 };
        last = f;
    }
    let how = if other.is_some() { " (taken by another CPU)" } else { "" };
    for attempt in 0..3 {
        let Some(r) = lateflush_once(other) else { t.skip("no memory"); return };
        if !r.got && !r.rest && r.free <= r.limit && attempt < 2 {
            say!("lateflush: round {} lost the memory to other allocations (free {} pages, limit {}), again", attempt + 1, r.free, r.limit);
            kthread::msleep(200);
            continue;
        }
        t.check(r.refused && r.held, &format!("memory is refused while the flush is not complete, and the pages stay queued{how}"));
        t.check(r.taken, &format!("somebody took the pages before the request{how}"));
        t.check(r.got, &format!("the same request gets memory once the flush is complete{how}, {} ms, free {} pages, limit {}, round {}", r.ms, r.free, r.limit, attempt + 1));
        t.check(!r.rest, &format!("the pages were taken off the queue for it{how}"));
        return;
    }
}

fn lateflush_once(other: Option<&AtomicU32>) -> Option<LateRes> {
    const N: usize = 1024;
    let mut frames: Vec<usize> = Vec::new();
    for _ in 0..N { match mm::buddy::alloc(0) { Some(f) => frames.push(f), None => break } }
    if frames.len() != N { for f in frames { mm::buddy::free(f, 0); } return None; }
    mm::vmm::set_hold_deferred(true);
    mm::vmm::test_defer(frames);
    let res = mm::buddy::reserve_pages();
    let (mut head, mut grabbed) = (0usize, 0usize); // a list through the grabbed blocks: no heap use while squeezed
    let mut keep = |p: usize, order: usize| {
        let hv = mm::phys_to_virt(p) as *mut usize;
        unsafe { hv.write(head); hv.add(1).write(order); }
        head = p;
        grabbed += 1;
        // Threads run with IRQs masked: let the tick through. A big block is far more work than a page, and 128 of them on
        // a slow host were 2 s without a tick, which the watchdog reports.
        if grabbed % if order > 0 { 4 } else { 128 } == 0 { kthread::msleep(1); }
    };
    while mm::buddy::free_pages() > res + 2048 { match mm::buddy::alloc(9) { Some(p) => keep(p, 9), None => break } }
    // To the first refusal, page cache included.
    let mut refused = false;
    for _ in 0..1 << 20 { match mm::buddy::alloc_user(0) { Some(p) => keep(p, 0), None => { refused = true; break } } }
    let held = mm::vmm::test_queued();
    let mut taken = true;
    if let Some(go) = other {
        mm::vmm::set_slow_free(true);
        mm::vmm::set_hold_deferred(false);
        go.store(2, Ordering::Release);
        let t0 = now();
        while mm::vmm::test_queued() && now() - t0 < 2_000_000_000 { mm::paging::tlb_service_pending(); core::hint::spin_loop(); }
        taken = !mm::vmm::test_queued();
    } else { mm::vmm::set_hold_deferred(false); }
    // Memory that a program gives back meanwhile goes first: the queue is needed only after that.
    let mut t0 = now();
    let mut got = mm::buddy::alloc_user(0);
    for _ in 0..1 << 20 {
        if !mm::vmm::test_queued() { break; }
        let Some(p) = got else { break };
        keep(p, 0);
        t0 = now();
        got = mm::buddy::alloc_user(0);
    }
    let ms = (now() - t0) / 1_000_000; // 100 and refused: the other CPU was away for longer than the allocator waits
    let rest = mm::vmm::test_queued();
    let free = mm::buddy::free_pages();
    mm::vmm::set_slow_free(false);
    if let Some(p) = got { mm::buddy::free(p, 0); }
    while head != 0 {
        let hv = mm::phys_to_virt(head) as *const usize;
        let (next, order) = unsafe { (hv.read(), hv.add(1).read()) };
        mm::buddy::free(head, order);
        head = next;
    }
    Some(LateRes { refused, held, taken, got: got.is_some(), rest, ms, free, limit: res })
}

// ── vheap: heap blocks made of scattered pages ─────────────────────────────

static VH_PTR: AtomicUsize = AtomicUsize::new(0);
static VH_IRQ: AtomicU32 = AtomicU32::new(0);
const VH_IRQ_SIZE: usize = 300 * 4096;
/// In IRQ context: a new block is refused, giving one back works.
extern "C" fn vh_irq_cb(_c: usize) {
    let refused = mm::vheap::alloc(8192).is_none();
    let p = VH_PTR.swap(0, Ordering::AcqRel);
    if p != 0 { unsafe { mm::vheap::free(p as *mut u8, VH_IRQ_SIZE); } }
    VH_IRQ.store(1 | (refused as u32) << 1, Ordering::Release);
}

static VH_BAD: AtomicU32 = AtomicU32::new(0);
static VH_DONE: AtomicU32 = AtomicU32::new(0);
/// Blocks of changing size, each word of each page stamped and checked: a stale translation or a block given out twice shows.
fn vh_stress(id: usize) {
    for round in 0..1000usize {
        let n = 2 + (round * 7 + id * 3) % 15;
        let Some(p) = mm::vheap::alloc(n * 4096) else { VH_BAD.fetch_add(1, Ordering::Relaxed); continue };
        let w = p as *mut usize;
        let stamp = |i: usize| id << 48 | round << 24 | i;
        for i in (0..n * 512).step_by(64) { unsafe { w.add(i).write_volatile(stamp(i)); } }
        if round % 16 == 0 { kthread::yield_now(); }
        for i in (0..n * 512).step_by(64) { if unsafe { w.add(i).read_volatile() } != stamp(i) { VH_BAD.fetch_add(1, Ordering::Relaxed); break; } }
        unsafe { mm::vheap::free(p, n * 4096); }
    }
    VH_DONE.fetch_add(1, Ordering::Release);
}

fn t_vheap() -> T {
    use mm::vheap::{self, phys_of};
    const P: usize = 4096;
    let mut t = T::new("vheap");
    let settle = || { let t0 = now(); while { vheap::purge(true); vheap::stats()[6] != 0 } && now() - t0 < 5_000_000_000 { kthread::msleep(2); } };
    // Pages the window's code holds, whatever the rest of the system does meanwhile.
    let own = || { let mut n = 0isize; mm::buddy::site_census(&mut |f, _, live, _| if f.ends_with("vheap.rs") { n += live; }); n };
    settle();
    let base = vheap::stats();
    // Contents, addresses, guard page. A neighbour of the block's pages is held so that they are not all adjacent.
    let mut held = Vec::new();
    let mut found = None;
    for _ in 0..64 {
        let Some(p) = vheap::alloc(4 * P + 1) else { break };
        let v = p as usize;
        if (1..5).any(|i| phys_of(v + i * P) != phys_of(v).map(|a| a + i * P)) { found = Some(v); break; }
        held.push(p);
        held.push(vheap::alloc(P).unwrap_or(core::ptr::null_mut()));
    }
    t.check(found.is_some(), "a block of 5 pages that are not adjacent");
    let Some(v) = found else { return t };
    for i in 0..5 * 512 { unsafe { (v as *mut usize).add(i).write_volatile(i ^ 0x5a5a); } }
    t.check((0..5 * 512).all(|i| phys_of(v + i * 8).map_or(false, |a| unsafe { (mm::phys_to_virt(a) as *const usize).read_volatile() } == i ^ 0x5a5a)),
        "each page is where the page tables say");
    t.check(phys_of(v + 5 * P).is_none(), "an unmapped page follows the block");
    let r0 = vheap::stats()[7];
    t.check(mm::virt_to_phys_range(v + P + 16, 100) == phys_of(v + P + 16), "physical address of a range inside one page");
    t.check(vheap::stats()[7] == r0, "that is not refused");
    t.check(mm::virt_to_phys_range(v, 5 * P).is_none() && vheap::stats()[7] == r0 + 1, "a range over pages that are not adjacent is refused and counted");
    t.check(crate::kmod::exports::virt_to_phys_for_test(v) == u64::MAX && vheap::stats()[7] == r0 + 2, "a module gets no physical address");
    // Free: nothing comes back before the flush is confirmed.
    vheap::set_hold(true);
    unsafe { vheap::free(v as *mut u8, 4 * P + 1); }
    vheap::purge(true);
    let pend = vheap::stats()[6];
    let other = vheap::alloc(4 * P + 1);
    t.check(phys_of(v).is_none() && pend >= 5 && other.map_or(false, |o| o as usize != v),
        "until the flush is confirmed the pages stay and the address is not used again");
    vheap::set_hold(false);
    if let Some(o) = other { unsafe { vheap::free(o, 4 * P + 1); } }
    for (i, p) in held.drain(..).enumerate() { if !p.is_null() { unsafe { vheap::free(p, if i % 2 == 0 { 4 * P + 1 } else { P }); } } }
    settle();
    t.check(vheap::stats()[6] == 0 && vheap::stats()[2] == base[2], "all given back after the flush");
    // Interrupt context.
    let big = vheap::alloc(VH_IRQ_SIZE);
    t.check(big.is_some(), "a block of 300 pages");
    VH_PTR.store(big.map_or(0, |p| p as usize), Ordering::Release);
    let tm = HrTimer::new(vh_irq_cb, 0, TimerMode::Irq);
    tm.start(2_000_000, 0);
    let t0 = now();
    while VH_IRQ.load(Ordering::Acquire) == 0 && now() - t0 < 1_000_000_000 { kthread::msleep(2); }
    let s = vheap::stats();
    t.check(VH_IRQ.load(Ordering::Acquire) == 3 && s[5] == base[5] + 1, "in an interrupt: a new block is refused and counted, freeing works");
    // Freeing with a spin lock held does not sleep, and the pages do not pile up although nobody there may wait for a flush.
    {
        let l = KSpinLock::new(0u32);
        let v0 = irqctx::sleep_violations();
        let late = || mm::paging::tlbstat::TIMEOUTS.load(Ordering::Relaxed);
        let (l0, mut most) = (late(), 0);
        for _ in 0..40 {
            let Some(p) = vheap::alloc(VH_IRQ_SIZE) else { break };
            let g = l.lock();
            unsafe { vheap::free(p, VH_IRQ_SIZE); }
            drop(g);
            most = most.max(vheap::stats()[6]);
            kthread::msleep(1);
        }
        t.check(irqctx::sleep_violations() == v0 && (most <= 900 || late() != l0),
            &format!("40 x 300 pages freed under a spin lock: no sleep, at most {} pages wait ({} flushes a CPU did not answer in time)", most, late() - l0));
    }
    settle();
    t.check(vheap::stats()[6] == 0, "blocks freed in atomic context are collected later");
    // The window is limited: the last requests fail, and work again after blocks are given back.
    let f0 = vheap::stats()[4];
    let mut all = Vec::new();
    // About 1 GiB of memory nobody touched before (the host may have to find each page) and back: in steps, others run in between.
    while let Some(p) = vheap::alloc(16 << 20) { all.push(p); if all.len() == 1024 { break; } kthread::msleep(1); }
    let n = all.len();
    t.check(n > 0 && n < 1024 && vheap::stats()[4] > f0, &format!("the window or memory runs out with an ordinary failure ({} x 16 MiB)", n));
    for p in all { unsafe { vheap::free(p, 16 << 20); } kthread::msleep(1); }
    settle();
    let again = vheap::alloc(16 << 20);
    t.check(again.is_some(), "after that a large block works again");
    if let Some(p) = again { unsafe { vheap::free(p, 16 << 20); } }
    settle();
    // Four threads, 1000 rounds each.
    let own0 = own();
    for id in 1..=4usize { if kthread::spawn("vheapt", move || vh_stress(id)).is_none() { VH_DONE.fetch_add(1, Ordering::Release); VH_BAD.fetch_add(1, Ordering::Relaxed); } }
    let t0 = now();
    while VH_DONE.load(Ordering::Acquire) < 4 && now() - t0 < 60_000_000_000 { kthread::msleep(5); }
    settle();
    let (bad, done, s) = (VH_BAD.load(Ordering::Relaxed), VH_DONE.load(Ordering::Acquire), vheap::stats());
    let lost = own() - own0;
    t.check(bad == 0 && done == 4, &format!("4 threads x 1000 rounds: contents right ({} wrong, {} threads done)", bad, done));
    t.check(s[2] == base[2] && s[6] == 0 && lost == 0, &format!("no page lost ({} live, {} pending, {} more pages in use)", s[2] as isize - base[2] as isize, s[6], lost));
    t
}

// ── kmodflush: module-window unmap from a process root reaches CPUs idling on the kernel root ───────────────
// Opt-in (`ktest=kmodflush`). The old unmap flushed "this root" and "every CPU on a user root": with the caller on a
// process root (x86_64 `get_kernel_root` is just the current CR3) neither ticket reached a CPU idle on the kernel root,
// which then kept stale module text after an unload/reload at the same address.
fn t_kmodflush() -> T {
    use mm::kmodwin::{self, Perm};
    use mm::vmm::AddressSpace;
    extern "C" { fn arch_alloc_page_table_root() -> usize; fn arch_set_page_table(root: usize); fn arch_load_kernel_page_table(); }
    let mut t = T::new("kmodflush");
    if !crate::kmod::window_ok() { t.check(false, "module window initialised"); return t; }
    let mut base = kmodwin::BASE + kmodwin::TEST_SLOT_OFF;
    for _ in 0..8 {
        if kmodwin::reserve(base, kmodwin::SLOT_ALIGN) { kmodwin::release(base, kmodwin::SLOT_ALIGN); break; }
        base -= kmodwin::SLOT_ALIGN;
    }
    let pp0 = kmodwin::present_pages();
    let (fa, fb) = (mm::buddy::alloc(0).unwrap(), mm::buddy::alloc(0).unwrap());
    unsafe {
        (mm::phys_to_virt(fa) as *mut u64).write_volatile(0xA11C_E000_0000_0001);
        (mm::phys_to_virt(fb) as *mut u64).write_volatile(0xB0B0_0000_0000_0002);
    }
    let proot = unsafe { arch_alloc_page_table_root() };
    if proot == 0 { t.skip("no page table root"); return t; }
    let as_ = AddressSpace::new(proot);
    let ncpu = sched::active_cpu_count();
    t.check(kmodwin::reserve(base, kmodwin::SLOT_ALIGN), "reserve test slot");
    t.check(unsafe { kmodwin::map(base, fa, Perm::RX) }, "map the old module page");
    // CPUs idling on the kernel root cache the module text: they read it, then sleep.
    let stop = Arc::new(AtomicBool::new(false));
    let reloaded = Arc::new(AtomicBool::new(false));
    let unloaded = Arc::new(AtomicBool::new(false));
    let stale = Arc::new(AtomicU64::new(0));
    let fresh = Arc::new(AtomicU64::new(0));
    let mut ths = Vec::new();
    for _ in 1..ncpu.max(1) {
        let (stop, reloaded, unloaded, stale, fresh) = (stop.clone(), reloaded.clone(), unloaded.clone(), stale.clone(), fresh.clone());
        let va = base;
        if let Some(th) = kthread::spawn("ktest-kmodflush", move || {
            let t0 = now();
            while !stop.load(Ordering::Relaxed) && now() - t0 < 3_000_000_000 {
                // Not while the module is unloaded (that read would fault): only the cached translation outlives it.
                if unloaded.load(Ordering::SeqCst) && !reloaded.load(Ordering::SeqCst) { kthread::msleep(1); continue; }
                let v = unsafe { (va as *const u64).read_volatile() };
                if reloaded.load(Ordering::SeqCst) {
                    if v == 0xB0B0_0000_0000_0002 { fresh.fetch_add(1, Ordering::Relaxed); }
                    else if v == 0xA11C_E000_0000_0001 { stale.fetch_add(1, Ordering::Relaxed); }
                }
                kthread::msleep(1);
            }
        }) { ths.push(th); }
    }
    let a = now();
    while now() - a < 30_000_000 { kthread::msleep(5); } // let the readers cache it and go idle
    unloaded.store(true, Ordering::SeqCst);
    let a = now();
    while now() - a < 20_000_000 { kthread::msleep(2); } // the readers are asleep now, CPUs idle on the kernel root
    // Unload from a process root.
    let ipis0 = mm::paging::tlbstat::IPIS.load(Ordering::Relaxed);
    unsafe { arch_set_page_table(proot); }
    let acked = kmodwin::unmap_and_free(base, kmodwin::SLOT_ALIGN, &[]);
    unsafe { arch_load_kernel_page_table(); }
    let ipis1 = mm::paging::tlbstat::IPIS.load(Ordering::Relaxed);
    #[cfg(target_arch = "x86_64")]
    if ncpu > 1 { t.check(ipis1 > ipis0, &format!("unmap from a process root sent shootdown IPIs ({} -> {})", ipis0, ipis1)); }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (ipis0, ipis1);
    let w = now();
    while !acked && kmodwin::parked() != 0 && now() - w < 2_000_000_000 { kmodwin::drain(); kthread::msleep(5); }
    t.check(kmodwin::parked() == 0, "the unmap completed (nothing parked)");
    // Reload at the same address with different contents.
    t.check(kmodwin::reserve(base, kmodwin::SLOT_ALIGN), "slot reusable at the same address");
    t.check(unsafe { kmodwin::map(base, fb, Perm::RX) }, "map the new module page at the same VA");
    reloaded.store(true, Ordering::SeqCst);
    let w = now();
    while now() - w < 100_000_000 { kthread::msleep(5); }
    stop.store(true, Ordering::Relaxed);
    for th in &ths { t.check(th.join_timeout(3_000_000_000), "join"); }
    t.check(stale.load(Ordering::Relaxed) == 0, &format!("no CPU read the unloaded module text ({} stale, {} fresh reads)", stale.load(Ordering::Relaxed), fresh.load(Ordering::Relaxed)));
    t.check(unsafe { (base as *const u64).read_volatile() } == 0xB0B0_0000_0000_0002, "the new contents are visible here");
    t.check(kmodwin::unmap_and_free(base, kmodwin::SLOT_ALIGN, &[fb]) || { kmodwin::drain(); true }, "unload again");
    mm::buddy::free(fa, 0);
    t.check(kmodwin::present_pages() == pp0, "no window pages left");
    drop(as_);
    t
}

// ── tlback: the TLB-flush acknowledgement is not interruptible ──────────────────────────────────────────
// Opt-in (`ktest=tlback`, x86_64). The target of a shootdown bumps its generation (the initiator reuses the memory once it
// sees it) and then reloads CR3. An interrupt between the two runs a handler on the old translations after the ack: both the
// IPI/spin-loop path and the dispatch path must hold IRQs masked from the ack to the reload and restore the caller's state.
fn t_tlback() -> T {
    let mut t = T::new("tlback");
    #[cfg(target_arch = "x86_64")]
    {
        let (a, b, after) = arch_x86_64::paging::ktest_ack_irq_state();
        t.check(a, "service_flush: IRQs masked between the ack and the CR3 reload (caller had them on)");
        t.check(b, "arch_set_page_table: IRQs masked between the ack and the CR3 write (caller had them on)");
        t.check(after, "the caller's IRQ state is restored");
    }
    #[cfg(not(target_arch = "x86_64"))]
    t.skip("x86_64 only (aarch64 flushes with broadcast TLBI, no acknowledgement)");
    t
}

static KAPI_RNG_CALLS: AtomicU32 = AtomicU32::new(0);
extern "C" fn kapi_fake_rng(p: *mut u8, n: usize) -> usize {
    KAPI_RNG_CALLS.fetch_add(1, Ordering::SeqCst);
    let n = n.min(8);
    for i in 0..n { unsafe { p.add(i).write(0xa5); } }
    n
}


static KP_PROBES: AtomicU32 = AtomicU32::new(0);
static KP_HOOKED: AtomicU32 = AtomicU32::new(0);
static KP_BAD: AtomicU32 = AtomicU32::new(0);
extern "C" fn kp_probe(ctx: usize, dev: *const kmod_abi::KPlatDev) -> bool {
    let d = unsafe { &*dev };
    if ctx != 0xc0de || d.size as usize != core::mem::size_of::<kmod_abi::KPlatDev>() || d.compat_idx != 1
        || d.reg[0].phys != 0x1000_0000 || d.reg[0].len != 0x200 || d.reg[1].phys != 0x2000 || d.nirq != 1 || d.irq[0] != 77
        || d.dma_offset != 0x4000_0000 { KP_BAD.fetch_add(1, Ordering::SeqCst); }
    KP_PROBES.fetch_add(1, Ordering::SeqCst);
    true
}
fn kp_hook(compat: &str) { if compat == "leandros,ktest-early2" { KP_HOOKED.fetch_add(1, Ordering::SeqCst); } }
extern "C" fn kp_quiet(_ctx: usize) -> bool { true }
extern "C" fn kp_busy(_ctx: usize) -> bool { false }

/// kmodpi P0: platform registry (module probes, replay of early announcements), board services, vmap, DMA quiesce.
fn kmodplat_checks(t: &mut T) {
    use crate::kmod::{exports, registry};
    use drivers::platform::{self, PlatDev};
    use kmod_abi::{KmodId, RegKind};
    for n in ["kapi_plat_register", "kapi_plat_unregister", "kapi_dtb_blob", "kapi_board_mac", "kapi_soc_stepping", "kapi_board_soc",
              "kapi_serror_checkpoint", "kapi_vmap", "kapi_vunmap", "kapi_dma_quiesce_register",
              "kapi_dma40_claim", "kapi_dma40_release", "kapi_dma40_start_cyclic", "kapi_dma40_stop", "kapi_dma40_position",
              "kapi_dma40_periods", "kapi_dma40_poll", "kapi_dma40_polled", "kapi_hdmi_sink_info", "kapi_pi5_pins", "kapi_proc_sd_register"] {
        t.check(exports::lookup(n).is_some(), "plat/board export in KSYMTAB");
    }
    // The Wi-Fi pins are for the module named brcmf only.
    t.check(exports::kapi_pi5_pins(KmodId(60020), 2, 0, core::ptr::null_mut()) == -1, "pi5_pins refused for a module not named brcmf");
    extern "C" fn no_text(_: usize, _: *mut u8, _: usize) -> isize { 0 }
    t.check(exports::kapi_proc_sd_register(KmodId(60020), no_text, 0) == -1, "/proc/leandros_sd refused for a module not named sdhci");
    // The built-in shutdown hook seam: replace-by-name, per-phase lookup, unregister.
    {
        use drivers::kenv::pm;
        fn h1() -> Option<alloc::string::String> { None }
        pm::register_shutdown("ktest-brcmf", pm::PHASE_WIFI, h1);
        pm::register_shutdown("ktest-brcmf", pm::PHASE_WIFI, h1);
        t.check(pm::shutdown_hooks(pm::PHASE_WIFI).len() == 1, "pm hook registered once per name");
        t.check(pm::shutdown_hooks(pm::PHASE_WIFI + 1).is_empty(), "pm hook not listed in another phase");
        pm::unregister("ktest-brcmf");
        t.check(pm::shutdown_hooks(pm::PHASE_WIFI).is_empty(), "pm hook unregistered");
    }
    // Registration argument checks.
    let own = KmodId(60020); // not 60010: kmodkapi_w2 counts that owner's records
    t.check(exports::kapi_plat_register(own, core::ptr::null(), 4, kp_probe, 0) == -22, "plat_register null compats -> -22");
    t.check(exports::kapi_plat_register(KmodId(0), b"a\0".as_ptr(), 2, kp_probe, 0) == -22, "plat_register owner 0 -> -22");
    // A device announced before any driver exists is claimed by a module registering later (the replay).
    let mut d = PlatDev::default();
    d.base = 0x1000_0000; d.size = 0x200; d.dma_offset = 0x4000_0000; d.irqs[0] = 77; d.nirq = 1;
    d.regs[1] = (0x2000, 0x10);
    platform::announce("leandros,ktest-early", d);
    t.check(platform::is_claimed("leandros,ktest-early") == Some(false), "early announced device stays unclaimed");
    let list = b"leandros,ktest-other\0leandros,ktest-early\0";
    KP_PROBES.store(0, Ordering::SeqCst);
    t.check(exports::kapi_plat_register(own, list.as_ptr(), list.len(), kp_probe, 0xc0de) == 0, "plat_register ok");
    t.check(KP_PROBES.load(Ordering::SeqCst) == 1 && KP_BAD.load(Ordering::SeqCst) == 0, "module probe saw the early device (KPlatDev fields, compat_idx 1)");
    t.check(platform::is_claimed("leandros,ktest-early") == Some(true), "early device claimed through kapi_plat_register");
    // Failed init: the registry takes the registration back and the device is unclaimed again.
    t.check(registry::reg_count(own) == 1, "plat registration recorded for the owner");
    t.check(registry::release_all(own), "release_all drops the plat registration");
    t.check(platform::is_claimed("leandros,ktest-early") == Some(false), "device unclaimed after the owner went");
    t.check(exports::kapi_plat_register(own, list.as_ptr(), list.len(), kp_probe, 0xc0de) == 0 && platform::is_claimed("leandros,ktest-early") == Some(true), "re-register claims it again");
    exports::kapi_plat_unregister(own);
    t.check(platform::is_claimed("leandros,ktest-early") == Some(false), "kapi_plat_unregister unclaims");
    // set_autoload replays devices announced before the hook existed.
    let old = platform::swap_autoload(0);
    platform::announce("leandros,ktest-early2", PlatDev::default());
    KP_HOOKED.store(0, Ordering::SeqCst);
    platform::set_autoload(kp_hook);
    t.check(KP_HOOKED.load(Ordering::SeqCst) == 1, "set_autoload replays an early announcement to the hook once");
    platform::replay_unclaimed();
    t.check(KP_HOOKED.load(Ordering::SeqCst) == 1, "a second replay does not re-fire");
    platform::swap_autoload(old);
    // Board services.
    let mut m = [0u8; 6];
    t.check(exports::kapi_board_mac(9, m.as_mut_ptr()) == -22 && exports::kapi_board_mac(0, core::ptr::null_mut()) == -22, "board_mac bad args -> -22");
    #[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
    { t.check(exports::kapi_board_mac(0, m.as_mut_ptr()) == -19, "board_mac off the Pi 5 -> -19");
      t.check(exports::kapi_soc_stepping() == -19, "soc_stepping off the Pi 5 -> -19"); }
    #[cfg(not(all(target_arch = "aarch64", any(feature = "rpi5", feature = "raspi4b"))))]
    t.check(exports::kapi_board_soc() == kmod_abi::plat::board_soc::NONE, "board_soc on a machine that is no Pi -> none");
    let mut n = 99usize;
    let p = exports::kapi_dtb_blob(&mut n);
    t.check(p.is_null() == (n == 0), "dtb_blob pointer and length agree");
    let _ = exports::kapi_serror_checkpoint();
    t.check(true, "serror_checkpoint returns");
    // vmap alias: a page written through the alias is visible through the direct map after clean.
    let pg = exports::kapi_page_alloc(0, 0);
    if pg != 0 {
        let pages = [pg];
        t.check(exports::kapi_vmap(core::ptr::null(), 1, 2) == 0 && exports::kapi_vmap(pages.as_ptr(), 0, 2) == 0 && exports::kapi_vmap(pages.as_ptr(), 1, 7) == 0, "vmap bad args -> 0");
        let odd = [pg + 8];
        t.check(exports::kapi_vmap(odd.as_ptr(), 1, 2) == 0, "vmap unaligned page -> 0");
        let va = exports::kapi_vmap(pages.as_ptr(), 1, 2);
        t.check(va != 0, "vmap one page");
        if va != 0 {
            unsafe { (va as *mut u32).write_volatile(0xfeed_0042); }
            exports::kapi_dma_sync(va, 64, 3);
            let hh = exports::kapi_phys_to_virt(pg) as *const u32;
            t.check(unsafe { hh.read_volatile() } == 0xfeed_0042, "write through the vmap alias visible in the direct map");
            exports::kapi_dma_sync(va, 64, 4);
            exports::kapi_dma_sync(va, 64, 5); // out of range: ignored
            exports::kapi_vunmap(va);
        }
        exports::kapi_page_free(pg, 0);
    }
    // dma40 handles + HDMI sink facts (kmodpi H1). Off a BCM2712 the channel calls fail cleanly.
    t.check(exports::kapi_dma40_release(0) < 0 && exports::kapi_dma40_release(99) < 0, "dma40 release bad handle -> errno");
    t.check(exports::kapi_dma40_stop(0) < 0 && exports::kapi_dma40_position(99) < 0, "dma40 stop/position bad handle -> errno");
    t.check(exports::kapi_dma40_start_cyclic(0, 0, 0, 0, 0, 0, 1) < 0 && exports::kapi_dma40_poll(0) < 0, "dma40 start_cyclic/poll bad handle -> errno");
    t.check(exports::kapi_dma40_periods(0) == 0, "dma40 periods bad handle -> 0");
    let c = exports::kapi_dma40_claim(-1);
    t.check(c > 0 || c < 0, "dma40 claim returns handle or errno");
    if c > 0 {
        t.check(exports::kapi_dma40_release(c as u32) == 0 && exports::kapi_dma40_release(c as u32) < 0, "dma40 claim/release once");
    } else {
        t.check(c == -19 || c == -16, "dma40 claim off-board -> -19/-16");
    }
    t.check(exports::kapi_hdmi_sink_info(core::ptr::null_mut()) == -22, "hdmi_sink_info null -> -22");
    let mut hs = kmod_abi::KHdmiSink::default();
    t.check(exports::kapi_hdmi_sink_info(&mut hs) == -22, "hdmi_sink_info size 0 -> -22");
    hs.size = core::mem::size_of::<kmod_abi::KHdmiSink>() as u32;
    t.check(exports::kapi_hdmi_sink_info(&mut hs) == 0 && hs.size == core::mem::size_of::<kmod_abi::KHdmiSink>() as u32
        && hs.state == drivers::hdmi_plat::sink_info().0, "hdmi_sink_info fills the record");
    // DMA quiesce hook: registered, name collisions refused, removed again on a failed init.
    let qo = KmodId(60021);
    let nm = b"ktest-q";
    t.check(exports::kapi_dma_quiesce_register(qo, core::ptr::null(), 7, 0, kp_quiet, 0) == -22 && exports::kapi_dma_quiesce_register(qo, nm.as_ptr(), 7, 5, kp_quiet, 0) == -22, "dma_quiesce bad args -> -22");
    t.check(exports::kapi_dma_quiesce_register(qo, nm.as_ptr(), 7, 0, kp_quiet, 1) == 0 && drivers::dma_shutdown::has("ktest-q"), "dma_quiesce registered");
    t.check(exports::kapi_dma_quiesce_register(KmodId(60022), nm.as_ptr(), 7, 0, kp_quiet, 1) == -17, "dma_quiesce duplicate name -> -17");
    t.check(registry::registrations_of_kind(qo, RegKind::DMAQ) == 1, "dma_quiesce recorded in the registry");
    // A hook that refuses a kexec: asked in its own stage only, gone with its owner.
    let nb = b"ktest-before";
    t.check(exports::kapi_dma_quiesce_register(qo, nb.as_ptr(), 12, 2, kp_busy, 1) == 0, "dma_quiesce stage 2 registered");
    t.check(drivers::dma_shutdown::run(drivers::dma_shutdown::Stage::Before).1.contains(&"ktest-before"), "a hook of stage 2 refuses a kexec");
    let before = drivers::dma_shutdown::count();
    t.check(registry::release_all(qo), "release_all drops the dma_quiesce registration");
    t.check(!drivers::dma_shutdown::has("ktest-q") && !drivers::dma_shutdown::has("ktest-before") && drivers::dma_shutdown::count() == before - 2, "quiesce entry removed after the failed init");
    // RP1 interrupt sources: bad arguments are refused everywhere; without an RP1 there is nothing to attach.
    extern "C" fn kp_irq(_c: usize) -> u32 { 0 }
    t.check(exports::kapi_rp1_irq_request(KmodId(0), 6, true, kp_irq, 0) == -22 && exports::kapi_rp1_irq_request(KmodId(60023), 64, true, kp_irq, 0) == -22, "rp1_irq_request bad args -> -22");
    #[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
    t.check(exports::kapi_rp1_irq_request(KmodId(60023), 6, true, kp_irq, 0) == -19, "rp1_irq_request off the Pi 5 -> -19");
    t.check(exports::kapi_rp1_irq_free(KmodId(60023), 6) == -19, "rp1_irq_free of an unheld source -> -19");
    t.check(exports::lookup("kapi_rp1_irq_request").is_some() && exports::lookup("kapi_rp1_irq_free").is_some(), "rp1 irq exports in KSYMTAB");
    // SPI request for the sdhci module (any-CPU routing, independent of V3D): bad arguments refused, no Pi 5 -> -19.
    t.check(exports::kapi_irq_request_spi_any(KmodId(0), 273, kp_irq, 0) == -22 && exports::kapi_irq_request_spi_any(KmodId(60023), 31, kp_irq, 0) == -22 && exports::kapi_irq_request_spi_any(KmodId(60023), 1020, kp_irq, 0) == -22, "irq_request_spi_any bad args -> -22");
    #[cfg(not(all(target_arch = "aarch64", feature = "rpi5")))]
    t.check(exports::kapi_irq_request_spi_any(KmodId(60023), 273, kp_irq, 0) == -19, "irq_request_spi_any off the Pi 5 -> -19");
    t.check(exports::lookup("kapi_irq_request_spi_any").is_some(), "irq_request_spi_any in KSYMTAB");
}

/// L5a: the PCI / memory / entropy kapi exports, called through the KSYMTAB addresses
/// (exactly what a module's relocations resolve to).
fn t_kmodkapi() -> T {
    use crate::kmod::{exports, registry};
    use kmod_abi::{sys, KPciDev, KmodId, RegKind, KMAP_MMIO, KMAP_WRITABLE};
    let mut t = T::new("kmodkapi");
    macro_rules! sym { ($n:literal, $ty:ty) => {{
        let a = exports::lookup($n);
        t.check(a.is_some(), concat!($n, " in KSYMTAB"));
        match a { Some(a) => Some(unsafe { core::mem::transmute::<usize, $ty>(a) }), None => None }
    }}; }
    t.check(exports::ksymtab().len() == exports::NEXPORTS, &format!("ksymtab length {} == {} (the sum of all tables)", exports::ksymtab().len(), exports::NEXPORTS));
    say!("kmodkapi: {} exports", exports::NEXPORTS);
    t.check(exports::lookup("kapi_wifi_register").is_some(), "kapi_wifi_register in KSYMTAB");
    for n in ["kapi_drm_register", "kapi_drm_offset_alloc", "kapi_drm_offset_release", "kapi_fence_wait", "kapi_syncobj_install",
              "kapi_syncobj_exists", "kapi_syncobj_in_fences", "kapi_fence_irq_hint", "kapi_kms_event_complete", "kapi_kms_vblank_handle"] {
        t.check(exports::lookup(n).is_some(), "drm class export in KSYMTAB");
    }
    t.check(exports::kapi_drm_register(KmodId(0), core::ptr::null(), 0) == -22, "drm_register(null table) = -22");
    t.check(exports::kapi_fence_wait(core::ptr::null(), 0, 0) == 0, "fence_wait(empty set) = 0");
    {
        // A fake offset round trip through the kernel's window, and an unknown syncobj.
        let off = exports::kapi_drm_offset_alloc(0x1234_5000, 0x2000);
        t.check(off != 0 && drivers::drm_offset::is_fake(off), "drm_offset_alloc gives a fake offset");
        exports::kapi_drm_offset_release(0x1234_5000);
        t.check(!exports::kapi_syncobj_exists(0xdead_beef, 1), "syncobj_exists(unknown) = false");
    }
    #[cfg(feature = "drv-wifi-stack")]
    {
        // Radio class: the C table must be refused when malformed, and a scan hit / failure must
        // survive the repr(C) round trip (the kernel re-parses the BSS from a synthetic beacon).
        use drivers::wifi_radio::*;
        t.check(exports::kapi_wifi_register(KmodId(0), core::ptr::null(), 0, core::ptr::null()) == -22, "wifi_register(null table) = -22");
        let ie: [u8; 20] = [0, 4, b'k', b'm', b'o', b'd', 1, 4, 0x82, 0x84, 0x8b, 0x96, 3, 1, 6, 5, 4, 0, 1, 0];
        let bss = drivers::wifi_frame::Bss {
            bssid: [2, 1, 2, 3, 4, 5], ssid: b"kmod".to_vec(), channel: 6, beacon_interval: 100, capability: 0x0411, tsf: 77,
            rates: alloc::vec![0x82, 0x84, 0x8b, 0x96], rsn: Some(drivers::wifi_frame::RsnInfo { version: 1, group: 0x000f_ac04, pairwise: alloc::vec![0x000f_ac04], akm: alloc::vec![0x000f_ac02, 0x000f_ac08], caps: 0x00c0 }), wpa1: false, ht: false, vht: false, dtim_period: 1,
            erp: None, rssi: -50, ies: ie.to_vec(),
        };
        let hit = ScanHit { bss, rssi: -50 };
        let back = hit_from_k(&hit_to_k(&hit));
        t.check(back.as_ref().map_or(false, |b| b.bss.bssid == hit.bss.bssid && b.bss.ssid == b"kmod" && b.bss.channel == 6
                && b.rssi == -50 && b.bss.ies == hit.bss.ies && b.bss.capability == 0x0411 && b.bss.tsf == 77
                && b.bss.rsn == hit.bss.rsn && b.bss.rates == hit.bss.rates), "scan hit (RSN, rates, IEs) survives KScanHit");
        let f = Fail::new(5, "handshake: no message 3").status(17).ieee_reason(15);
        let fb = fail_from_k(&fail_to_k(&f));
        t.check(fb.reason == 5 && fb.ieee_status == 17 && fb.ieee_reason == 15 && !fb.fw_assert && fb.msg == f.msg, "Fail survives KWifiFail");
    }
    {
        use crate::kmod::exports::{kapi_input_register, kapi_input_set_caps};
        t.check(kapi_input_register(KmodId(0), 7, core::ptr::null(), 0, 0, 0, 0) == -22, "kapi_input_register bad kind -> -22");
        t.check(crate::kmod::exports::kapi_input_unregister(0) == -22, "kapi_input_unregister fixed node -> -22");
        t.check(crate::kmod::exports::kapi_input_unregister(99) == -22, "kapi_input_unregister unknown node -> -22");
        t.check(kapi_input_register(KmodId(0), 2, core::ptr::null(), 0, 0, 0, 0) == -22, "kapi_input_register dev kind null name -> -22");
        t.check(crate::kmod::exports::kapi_usb_intr_open(0xdead, 0x81, 8) == -19, "kapi_usb_intr_open bad handle -> -19");
        t.check(crate::kmod::exports::kapi_usb_intr_open(1, 0x81, 0) == -22, "kapi_usb_intr_open max 0 -> -22");
        t.check(crate::kmod::exports::kapi_usb_bulk_open(0xdead, 0) == -19, "kapi_usb_bulk_open bad handle -> -19");
        t.check(crate::kmod::exports::kapi_usb_bulk(0xdead, 1, 0, core::ptr::null_mut(), 0, 1_000_000) == -19, "kapi_usb_bulk bad pipe -> -19");
        t.check(crate::kmod::exports::kapi_usb_bulk(0xdead, 1, 0, core::ptr::null_mut(), 8, 1_000_000) == -22, "kapi_usb_bulk null buf -> -22");
        t.check(crate::kmod::exports::kapi_usb_bt_open(0xdead) == -19, "kapi_usb_bt_open bad handle -> -19");
        t.check(crate::kmod::exports::kapi_usb_bt_send(0xdead, 0, [0u8; 3].as_ptr(), 3) == -19, "kapi_usb_bt_send bad pipe -> -19");
        t.check(crate::kmod::exports::kapi_usb_bt_poll(0xdead, [0u8; 4].as_mut_ptr(), 4, &mut 0u32) == -19, "kapi_usb_bt_poll bad pipe -> -19");
        t.check(crate::kmod::exports::kapi_hci_rx(0xdead, [1u8; 3].as_ptr(), 3) == -19, "kapi_hci_rx bad handle -> -19");
        t.check(crate::kmod::exports::kapi_hci_ctl(0, 2) == -19 && crate::kmod::exports::kapi_hci_tx_pop(0, core::ptr::null_mut(), 0) == -19, "kapi_hci_ctl/tx_pop bad handle -> -19");
        t.check(crate::kmod::exports::kapi_usb_intr_poll(0xdead, core::ptr::null_mut(), 0) == -19, "kapi_usb_intr_poll bad pipe -> -19");
        t.check(crate::kmod::exports::kapi_usb_intr_out(0xdead, [0u8].as_ptr(), 1) == -19, "kapi_usb_intr_out bad pipe -> -19");
        t.check(crate::kmod::exports::kapi_usb_intr_out(0xdead, core::ptr::null(), 1) == -22, "kapi_usb_intr_out null -> -22");
        t.check(kapi_input_set_caps(5, core::ptr::null(), 0, core::ptr::null(), 0) == -22, "kapi_input_set_caps bad node -> -22");
        t.check(kapi_input_set_caps(1, core::ptr::null(), 4, core::ptr::null(), 0) == -22, "kapi_input_set_caps null rel -> -22");
    }
    {
        use kmod_abi::{KBlkDesc, KBlkOps};
        let r = crate::kmod::exports::kapi_blk_register(KmodId(0), core::ptr::null::<KBlkDesc>(), core::ptr::null::<KBlkOps>(), 0);
        t.check(r == -22, "kapi_blk_register null desc/ops -> -22");
        extern "C" fn io(_: usize, _: u64, _: *mut u8, _: u32) -> i32 { -5 }
        extern "C" fn flush(_: usize) -> i32 { 0 }
        let ops = KBlkOps { size: core::mem::size_of::<KBlkOps>() as u32, read: io, write: io, try_write: None, flush, inflight: None, wait_ns: None, rw_pages: None, dma_epoch: None, discard: None, discard_limits: None, start_stop: None, set_access: None };
        let mut d = KBlkDesc::zeroed();
        d.size = kmod_abi::KBLK_DESC_V0_SIZE as u32 - 1;
        t.check(crate::kmod::exports::kapi_blk_register(KmodId(0), &d, &ops, 0) == -22, "kapi_blk_register short desc -> -22");
        t.check(crate::kmod::exports::kapi_blk_remove(-1) == -22, "kapi_blk_remove(-1) -> -22");
    {
        // What a file-system module that writes uses: a stale fence id reaches no device, and a scope ends with its token.
        use crate::kmod::exports as x;
        t.check(x::kapi_blk_write(0, 0, [0u8; 512].as_ptr(), 512, 0) == -30 && x::kapi_blk_fence_release(0) == -2, "a write without a fence is EROFS");
        let l = x::kapi_iolock_new(b"kt_io".as_ptr(), 5, 1);
        let tok = x::kapi_iolock_lock(l, 0);
        let mut st = kmod_fs::abi::KIoLockStat::default();
        x::kapi_iolock_stat(l, 1, &mut st);
        t.check(l != 0 && tok == 0 && st.owner == sched::current_pid() && st.waiters == 0 && st.win_acquires == 1, &format!("I/O lock held: token {} {:?}", tok, st));
        t.check(x::kapi_iolock_lock(l, kmod_fs::abi::KIOL_NOWAIT) == -11 && x::kapi_iolock_lock(l, 9) == -22, "a held I/O lock is EAGAIN without a wait");
        x::kapi_iolock_unlock(l, tok);
        x::kapi_iolock_stat(l, 1, &mut st);
        t.check(st.owner == 0 && st.win_acquires == 0, "I/O lock free, window started again");
        let tok = x::kapi_iolock_lock(l, kmod_fs::abi::KIOL_NOWAIT);
        x::kapi_iolock_unlock(l, tok);
        t.check(tok == 0, "a free I/O lock is taken without a wait");
        x::kapi_iolock_free(l);
        let mut pa = [0u64; 2];
        t.check(x::kapi_user_pages_pin(0x1001, 0, pa.as_mut_ptr(), 2) == -14 && x::kapi_user_pages_pin(0x1000, 0, pa.as_mut_ptr(), 0) == -22, "bad user pages are not pinned");
        let ks = unsafe { &*x::kapi_kstore_ops() };
        let (key, mut from) = (u64::MAX - 1, 0u64);
        let mut fr = [0usize; 2];
        t.check((ks.atime_due)(key, 5, 1) == 1 && (ks.is_orphan)(key) == 0 && (ks.frames_from)(key, &mut from, fr.as_mut_ptr(), 2) == 0
            && (ks.orphans)(key, key, pa.as_mut_ptr(), 2) == 0 && (ks.drop_unused_range)(key, 0, 9) == 0, "the page cache knows nothing of an unknown file");
        let pool = x::kapi_nofail_new(2);
        t.check(pool != 0 && x::kapi_nofail_refill(pool) == 0, "no-fail pool made and filled");
        let tok = x::kapi_nofail_enter(pool, 1, 0);
        let (inside, again) = (x::kapi_nofail_state(), x::kapi_nofail_enter(pool, 0, 0));
        x::kapi_nofail_exit(tok);
        x::kapi_nofail_exit(tok);
        let after = x::kapi_nofail_state();
        x::kapi_nofail_free(pool);
        t.check(tok != 0 && inside & 1 != 0 && again == 0 && after & 1 == 0, &format!("no-fail scope: token {} inside {} nested {} after {}", tok, inside, again, after));
    }
    }
    kmodplat_checks(&mut t);
    let find = sym!("kapi_pci_find", sys::PciFindFn);
    let rd = sym!("kapi_pci_cfg_read", sys::PciCfgReadFn);
    let wr = sym!("kapi_pci_cfg_write", sys::PciCfgWriteFn);
    let map = sym!("kapi_map_device", sys::MapDeviceFn);
    let p2v = sym!("kapi_phys_to_virt", sys::PhysToVirtFn);
    let pa = sym!("kapi_page_alloc", sys::PageAllocFn);
    let pf = sym!("kapi_page_free", sys::PageFreeFn);
    let hw = sym!("kapi_hwrng_register", sys::HwrngRegisterFn);
    let (Some(find), Some(rd), Some(wr), Some(map), Some(p2v), Some(pa), Some(pf), Some(hw)) =
        (find, rd, wr, map, p2v, pa, pf, hw) else { return t };

    unsafe {
        // PCI: virtio-rng (QEMU provides it on the default machine); any 1af4 device otherwise.
        let mut d = KPciDev::default();
        let mut rc = find(0x1af4, 0x1044, 0, &mut d);
        if rc != 0 { rc = find(0x1af4, 0xffff, 0, &mut d); }
        t.check(find(0x1af4, 0x1044, 0, core::ptr::null_mut()) == -22, "pci_find null out -> -22");
        let mut none = KPciDev::default();
        t.check(find(0xdead, 0xbeef, 0, &mut none) == -19, "pci_find no match -> -19");
        if rc == 0 {
            t.check(d.vendor == 0x1af4, "pci_find vendor");
            t.check(rd(d.bdf, 0, 2) == 0x1af4, "cfg_read vendor via bdf (16-bit)");
            t.check(rd(d.bdf, 0, 4) == (d.device as u32) << 16 | 0x1af4, "cfg_read id dword (32-bit)");
            t.check(rd(d.bdf, 0, 1) == 0xf4, "cfg_read byte");
            t.check(rd(d.bdf, 0, 3) == u32::MAX && rd(d.bdf, 0x100, 2) == u32::MAX, "bad width / offset -> all ones");
            let cmd = rd(d.bdf, 4, 2);
            wr(d.bdf, 4, 2, cmd); // write-back of the same value must be harmless
            t.check(rd(d.bdf, 4, 2) == cmd, "cfg_write command round trip");
            let bar = d.bars.iter().copied().find(|b| *b != 0 && b & 1 == 0);
            if let Some(b) = bar {
                let phys = (b & !0xf) as u64;
                let v = map(phys, 0x1000, KMAP_WRITABLE | KMAP_MMIO);
                t.check(v == 0 || v == p2v(phys), "map_device returns the HHDM alias or 0");
            } else { say!("kmodkapi: no 32-bit memory BAR on the device, map_device skipped"); }
        } else { t.skip("no 1af4 PCI device in this VM"); }
        t.check(map(0x1000, 0, KMAP_WRITABLE) == 0, "map_device len 0 -> 0");

        // Pages
        let p = pa(0, 1 << 32);
        t.check(p != 0 && p < (1 << 32) && p & 0xfff == 0, "page_alloc(0, below 4G) < 4G");
        if p != 0 {
            let v = p2v(p) as *mut u32;
            v.write_volatile(0x5eed_1234);
            t.check(v.read_volatile() == 0x5eed_1234, "page_alloc page is writable through phys_to_virt");
            pf(p, 0);
        }
        let q = pa(0, 0);
        t.check(q != 0, "page_alloc(0, any)");
        if q != 0 { pf(q, 0); }
        t.check(pa(mm::buddy::MAX_ORDER as u32, 0) == 0, "page_alloc order MAX_ORDER refused");

        // Hardware RNG registration reseeds at once.
        let owner = KmodId(60001);
        let _ghw = crate::kmod::gate::create(owner); // kapi_hwrng_register needs the owner's gate (-19 without)
        let name = b"ktest-hwrng";
        KAPI_RNG_CALLS.store(0, Ordering::SeqCst);
        t.check(hw(owner, core::ptr::null(), 0, kapi_fake_rng) == -22, "hwrng_register empty name -> -22");
        let r = hw(owner, name.as_ptr(), name.len(), kapi_fake_rng);
        t.check(r == 0, "hwrng_register ok");
        let mut c = KAPI_RNG_CALLS.load(Ordering::SeqCst);
        if c == 0 { sched::random::reseed_now(); c = KAPI_RNG_CALLS.load(Ordering::SeqCst); }
        t.check(c >= 1, &format!("late source was read by the reseed (calls {})", c));
        let mut seen = false;
        registry::registrations(owner, &mut |k, _| if k == RegKind::HWRNG { seen = true });
        t.check(seen, "HWRNG registration recorded for the owner");
    }
    kmodkapi_l6a(&mut t);
    kmodkapi_l7a(&mut t);
    kmodkapi_w2(&mut t);
    kmodkapi_thermal(&mut t);
    kmodkapi_k2a(&mut t);
    kmodkapi_kms_abi(&mut t);
    kmodkapi_k2b(&mut t);
    kmodkapi_nv(&mut t);
    kmodkapi_failed_keep(&mut t);
    t
}

static FAILED_KEEP_INITS: AtomicU32 = AtomicU32::new(0);
/// Stands for the init of a module that hands the kernel a permanent table and then fails.
extern "C" fn failed_keep_init(cx: *const kmod_abi::KmodCtx) -> i32 {
    FAILED_KEEP_INITS.fetch_add(1, Ordering::SeqCst);
    crate::kmod::registry::note_registration(unsafe { (*cx).owner }, kmod_abi::RegKind::THERMAL_CLASS, 0);
    -5
}

/// A failed init that leaves a permanent registration: the module stays, and a second load says so instead of
/// "already loaded" (which `kmodload` covers for the other case: nothing left, the retry runs init again).
/// Last in the test: the entry and its pages stay until reboot.
fn kmodkapi_failed_keep(t: &mut T) {
    use crate::kmod::{self, KmodErr, Source};
    use mm::kmodwin;
    #[cfg(target_arch = "x86_64")]
    const M: u16 = 62;
    #[cfg(target_arch = "aarch64")]
    const M: u16 = 183;
    let slot = (kmodwin::BASE + kmodwin::TEST_SLOT_OFF) as u64 + kmodwin::SLOT_ALIGN as u64;
    let text = kmod_elf::text_tailcall(M, failed_keep_init as *const () as u64);
    let img = kmod_elf::synth(M, kmod::buildid::build_id(), slot, "kt_keep", &text, b"kmodkapi", &[0; 8], 0);
    let pages = kmodwin::present_pages();
    let r = kmod::load_image(&img, Source::Ktest);
    t.check(matches!(r, Err(KmodErr::Init(-5))), "failing init with a permanent registration -> Init(-5)");
    let mut failed = false;
    kmod::for_each(&mut |m| { if kmod::name_str(&m.name) == "kt_keep" && m.state == kmod::State::Failed { failed = true; } });
    t.check(failed && kmodwin::present_pages() > pages, "the module stays Failed, its pages mapped");
    let r = kmod::load_image(&img, Source::Ktest);
    t.check(matches!(r, Err(KmodErr::SlotBusy)), "a second load is EBUSY, not \"already loaded\"");
    t.check(FAILED_KEEP_INITS.load(Ordering::SeqCst) == 1, "and init did not run again");
}

static KT_WAKES: AtomicU32 = AtomicU32::new(0);
static KT_NIF_SENT: AtomicU32 = AtomicU32::new(0);
static KT_PM: AtomicU32 = AtomicU32::new(0);

extern "C" fn kt_irq(_c: usize) -> u32 { 0 }
extern "C" fn kt_nsend(_c: usize, _b: *const u8, len: usize) -> bool { KT_NIF_SENT.fetch_add(len as u32, Ordering::SeqCst); true }
extern "C" fn kt_ntrue(_c: usize) -> bool { true }
extern "C" fn kt_nfalse(_c: usize) -> bool { false }
extern "C" fn kt_rxall(_c: usize, on: bool) -> bool { on }
extern "C" fn kt_nrecv(_c: usize, _b: *mut u8, _cap: usize) -> i32 { -1 }
extern "C" fn kt_nmac(_c: usize, o: *mut u8) -> bool { unsafe { core::ptr::copy_nonoverlapping([2u8, 0x4b, 0x54, 0, 0, 1].as_ptr(), o, 6); } true }
extern "C" fn kt_nlink(_c: usize, up: *mut bool, mbps: *mut u32, full: *mut bool) { unsafe { *up = true; *mbps = 1000; *full = true; } }
extern "C" fn kt_ngen(_c: usize) -> u32 { 7 }
fn kt_put(s: &str, b: *mut u8, cap: usize) -> usize { let n = s.len().min(cap); unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), b, n); } n }
extern "C" fn kt_ninfo(_c: usize, b: *mut u8, cap: usize) -> usize { kt_put("driver: ktest\n", b, cap) }
extern "C" fn kt_nname(_c: usize, b: *mut u8, cap: usize) -> usize { kt_put("kt-nic", b, cap) }
extern "C" fn kt_pm_ok(c: usize, b: *mut u8, cap: usize) -> i32 { KT_PM.fetch_add(c as u32, Ordering::SeqCst); kt_put("pm ok", b, cap) as i32 }
extern "C" fn kt_pm_err(_c: usize, b: *mut u8, cap: usize) -> i32 { -(kt_put("pm bad", b, cap) as i32) }

/// L6a: PCI enable/caps, IRQ errors, wait queue, late netdev registration, pm hooks.
static KT_TICKS: AtomicUsize = AtomicUsize::new(0);
extern "C" fn kt_tick(ctx: usize) { KT_TICKS.fetch_add(ctx, Ordering::SeqCst); }
static KT_W2_TICKS: AtomicUsize = AtomicUsize::new(0);
extern "C" fn kt_w2_tick(ctx: usize) { KT_W2_TICKS.fetch_add(ctx, Ordering::SeqCst); }
extern "C" fn kt_probe_no(_i: *const kmod_abi::KUsbIf, _ctx: usize) -> i32 { 1 }
extern "C" fn kt_cinfo(_c: usize, o: *mut kmod_abi::KCamInfo) -> i32 {
    unsafe { *o = kmod_abi::KCamInfo { bcd: 0x0110, slot: 200, nformats: 1 }; } 0
}
extern "C" fn kt_cformat(_c: usize, i: u32, o: *mut kmod_abi::KFormat) -> i32 {
    if i != 0 { return -22; }
    unsafe { *o = kmod_abi::KFormat { index: 1, kind: kmod_abi::KFMT_MJPEG, bpp: 0, default_frame: 1, nframes: 1 }; } 0
}
extern "C" fn kt_cframe(_c: usize, f: u32, j: u32, o: *mut kmod_abi::KFrame) -> i32 {
    if f != 0 || j != 0 { return -22; }
    unsafe { *o = kmod_abi::KFrame { index: 1, _pad: 0, width: 320, height: 240, _pad2: 0, max_size: 65536, interval: 333333 }; } 0
}
extern "C" fn kt_cstart(_c: usize, _f: u8, _fr: u8, _i: u32, _b: *const kmod_abi::KCamBuf, _n: u32) -> i32 { 0 }
extern "C" fn kt_cstop(_c: usize) {}
extern "C" fn kt_cpoll(_c: usize) -> u32 { 0 }
extern "C" fn kt_cready(_c: usize) -> u32 { 0 }
extern "C" fn kt_cgone(_c: usize) -> bool { false }
extern "C" fn kt_cq(_c: usize, _i: u32) -> i32 { 0 }
extern "C" fn kt_cdq(_c: usize, _o: *mut kmod_abi::KCamDone) -> i32 { -11 }
extern "C" fn kt_cctl(_c: usize, _id: u32, _s: bool, _v: u32, _o: *mut u32) -> i32 { -22 }
static KT_CAM_OPS: kmod_abi::KCameraOps = kmod_abi::KCameraOps {
    info: kt_cinfo, format: kt_cformat, frame: kt_cframe, stream_start: kt_cstart, stream_stop: kt_cstop,
    stream_poll: kt_cpoll, stream_ready: kt_cready, stream_gone: kt_cgone, stream_qbuf: kt_cq,
    stream_dqbuf: kt_cdq, control: kt_cctl,
};

/// L7a: camera registration, USB class registration/matching and tick callbacks through the kapi.
extern "C" fn kt_pm_w2(_: usize, _: *mut u8, _: usize) -> i32 { 0 }

/// kmodW2 W2-1: failed-init cleanup for every callback kind, virt_to_phys, pm2 ordering.
/// Threads that do not listen to the stop: they run until `W2_DEAF_END` (at most 30 s).
static W2_DEAF: AtomicU32 = AtomicU32::new(0);
static W2_DEAF_END: AtomicU32 = AtomicU32::new(0);
extern "C" fn w2_deaf(_: *mut u8) {
    W2_DEAF.fetch_add(1, Ordering::SeqCst);
    let end = now() + 30_000_000_000;
    while now() < end && W2_DEAF_END.load(Ordering::SeqCst) == 0 { kthread::msleep(5); }
    W2_DEAF.fetch_sub(1, Ordering::SeqCst);
}

/// After the stop, looks whether the object registered before it is still there: 3 = running, 1 yes, 2 no.
static W2_SAW: AtomicU32 = AtomicU32::new(0);
extern "C" fn w2_user(ticks_without: *mut u8) {
    W2_SAW.store(3, Ordering::SeqCst);
    let end = now() + 20_000_000_000;
    while now() < end && !crate::kmod::exports::kapi_kthread_should_stop() { kthread::msleep(1); }
    kthread::msleep(20);
    W2_SAW.store(if usb::class::tick_count() > ticks_without as usize { 1 } else { 2 }, Ordering::SeqCst);
}

static W2_KTH: AtomicU32 = AtomicU32::new(0);
/// Runs until its module is told to stop (at most 20 s): 1 = running, 2 = told to stop, 3 = gave up.
extern "C" fn w2_kthread(_: *mut u8) {
    W2_KTH.store(1, Ordering::SeqCst);
    let end = now() + 20_000_000_000;
    while now() < end {
        if crate::kmod::exports::kapi_kthread_should_stop() { W2_KTH.store(2, Ordering::SeqCst); return; }
        kthread::msleep(1);
    }
    W2_KTH.store(3, Ordering::SeqCst);
}

/// The generation each thermal callback ran under (0xffff = not called): temp, trips, attrs, read, label.
static TH_GEN: [AtomicU32; 5] = [const { AtomicU32::new(0xffff) }; 5];
fn th_note(i: usize) { TH_GEN[i].store(sched::kmodgen::get() as u32, Ordering::SeqCst); }
extern "C" fn th_temp(ctx: usize, out: *mut i32) -> i32 { th_note(0); unsafe { *out = ctx as i32 }; 0 }
extern "C" fn th_trips(_: usize, _: *mut kmod_abi::thermal::KTrip, _: u32) -> i32 { th_note(1); 0 }
extern "C" fn th_attrs(_: usize, _: u32) -> u32 { th_note(2); kmod_abi::thermal::HW_INPUT | kmod_abi::thermal::HW_LABEL }
extern "C" fn th_read(ctx: usize, _: u32, _: u32, out: *mut i64) -> i32 { th_note(3); unsafe { *out = ctx as i64 }; 0 }
extern "C" fn th_label(_: usize, _: u32, buf: *mut u8, cap: usize) -> usize {
    th_note(4);
    let s = &b"ktest"[..cap.min(5)];
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), buf, s.len()) };
    s.len()
}

/// The callbacks of a thermal provider run under the provider's generation, whoever reads the file.
fn kmodkapi_thermal(t: &mut T) {
    use crate::kmod::{exports, registry};
    use drivers::thermal_shim as shim;
    use kmod_abi::{thermal::*, KmodId};
    if !shim::present() { say!("kmodkapi: thermal: no core in this kernel, not tested"); return; }
    let (owner, reader) = (KmodId(60013), 60014u16);
    let _g = crate::kmod::gate::create(owner);
    let mut z = KTzOps { size: core::mem::size_of::<KTzOps>() as u32, ctx: 41_000, type_name: [0; 20], flags: TZ_NO_HWMON,
        poll_ms: 0, get_temp: th_temp, get_trips: th_trips };
    z.type_name[..8].copy_from_slice(b"ktest-tz");
    let mut h = KHwmonOps { size: core::mem::size_of::<KHwmonOps>() as u32, ctx: 42_000, name: [0; 20], parent: 0, parent_id: [0; 24],
        nchan: 1, attrs: th_attrs, read: th_read, label: th_label };
    h.name[..7].copy_from_slice(b"ktesthw");
    let zid = exports::kapi_thermal_zone_register(owner, &z as *const KTzOps as *const u8, core::mem::size_of::<KTzOps>());
    let hid = exports::kapi_hwmon_register(owner, &h as *const KHwmonOps as *const u8, core::mem::size_of::<KHwmonOps>());
    t.check(zid >= 0 && hid >= 0, "thermal: zone and chip registered");
    if zid >= 0 && hid >= 0 {
        t.check(TH_GEN[1].load(Ordering::SeqCst) == owner.0 as u32, "thermal: get_trips at the registration runs as the provider");
        TH_GEN[1].store(0xffff, Ordering::SeqCst);
        let read = |kind: u32, id: i32, name: &str| {
            let mut b = [0u8; 64];
            let _in = sched::kmodgen::Entered::enter(reader);
            let r = shim::show(kind, id as u32, name, &mut b);
            let back = sched::kmodgen::get() == reader;
            (r.map(|n| alloc::string::String::from(alloc::string::String::from_utf8_lossy(&b[..n]).trim())), back)
        };
        let (temp, b0) = read(KIND_ZONE, zid, "temp");
        let (input, b1) = read(KIND_HWMON, hid, "temp1_input");
        let (label, b2) = read(KIND_HWMON, hid, "temp1_label");
        t.check(temp.as_deref() == Ok("41000") && input.as_deref() == Ok("42000") && label.as_deref() == Ok("ktest"), "thermal: the files show the provider's values");
        t.check(b0 && b1 && b2, "thermal: the reader's generation is back after each call");
        exports::kapi_thermal_trips_changed(zid as u32);
        let g: Vec<u32> = TH_GEN.iter().map(|g| g.load(Ordering::SeqCst)).collect();
        t.check(g.iter().all(|g| *g == owner.0 as u32), &format!("thermal: every callback ran as the provider {} (got {:?})", owner.0, g));
    }
    t.check(registry::release_all(owner) && registry::reg_count(owner) == 0, "thermal: failed init releases zone and chip");
    let mut b = [0u8; 16];
    t.check(zid < 0 || shim::show(KIND_ZONE, zid as u32, "type", &mut b).is_err(), "thermal: the zone is gone");

    // The objects of `owner` are gone in the core, its records are left; another provider got the ids meanwhile.
    let other = KmodId(60015);
    let _g2 = crate::kmod::gate::create(other);
    let add = |who: KmodId| (exports::kapi_thermal_zone_register(who, &z as *const KTzOps as *const u8, core::mem::size_of::<KTzOps>()),
        exports::kapi_hwmon_register(who, &h as *const KHwmonOps as *const u8, core::mem::size_of::<KHwmonOps>()));
    let old = add(owner);
    let gone = old.0 >= 0 && old.1 >= 0 && shim::zone_unregister(owner.0 as u32, old.0 as u32) == 0 && shim::hwmon_unregister(owner.0 as u32, old.1 as u32) == 0;
    let new = add(other);
    t.check(gone && new == old, "thermal: another provider gets the ids of objects that are gone");
    t.check(registry::release_all(owner) && registry::reg_count(owner) == 0, "thermal: records of objects that are gone are released");
    let there = |kind: u32, id: i32| { let mut b = [0u8; 16]; id >= 0 && shim::show(kind, id as u32, if kind == KIND_ZONE { "type" } else { "name" }, &mut b).is_ok() };
    t.check(there(KIND_ZONE, new.0) && there(KIND_HWMON, new.1), "thermal: the other provider's objects with these ids stay");
    t.check(registry::release_all(other) && !there(KIND_ZONE, new.0) && !there(KIND_HWMON, new.1), "thermal: and go with their own provider");
    crate::kmod::gate::remove(other);
    crate::kmod::gate::remove(owner);
}

fn kmodkapi_w2(t: &mut T) {
    use crate::kmod::{exports, registry};
    use kmod_abi::{pm_phase, sys, KPmOps, KmodId, RegKind};
    let owner = KmodId(60010);
    let _g2 = (crate::kmod::gate::create(owner), crate::kmod::gate::create(KmodId(60011)));
    unsafe {
        // tick: a failed init must take its callback back and leave no record.
        let treg: sys::TickRegisterFn = core::mem::transmute(exports::lookup("kapi_tick_register").unwrap());
        let tc = usb::class::tick_count();
        t.check(treg(owner, kt_w2_tick, 5) == 0, "w2: tick_register ok");
        t.check(registry::reg_count(owner) == 1, "w2: tick registration recorded");
        t.check(registry::release_all(owner), "w2: failed init releases a tick callback");
        t.check(usb::class::tick_count() == tc && registry::reg_count(owner) == 0, "w2: tick callback gone, record gone");
        let b = KT_W2_TICKS.load(Ordering::SeqCst);
        usb::class::tick();
        t.check(KT_W2_TICKS.load(Ordering::SeqCst) == b, "w2: released tick callback no longer runs");

        // pm: two owners can register (a list), each removed on its own failed init.
        let preg: sys::PmRegisterFn = core::mem::transmute(exports::lookup("kapi_pm_register").unwrap());
        let preg2: sys::PmRegister2Fn = core::mem::transmute(exports::lookup("kapi_pm_register2").unwrap());
        let other = KmodId(60011);
        t.check(preg(owner, Some(kt_pm_w2), Some(kt_pm_w2), None, 1) == 0, "w2: pm_register ok");
        t.check(preg(other, Some(kt_pm_w2), None, None, 2) == 0, "w2: second pm_register ok (list, no -16)");
        let ops = KPmOps { size: core::mem::size_of::<KPmOps>() as u32, phase: pm_phase::GPU, suspend: Some(kt_pm_w2),
                           resume: None, freeze: None, thaw: None, shutdown: Some(kt_pm_w2), kexec_quiesce: None, resume_check: None, unload_quiesce: None };
        t.check(preg2(owner, &ops, 3) == 0, "w2: pm_register2 ok");
        t.check(preg2(owner, core::ptr::null(), 3) == -22, "w2: pm_register2 null -> -22");
        let bad = KPmOps { phase: 99, ..ops };
        t.check(preg2(owner, &bad, 3) == -22, "w2: pm_register2 bad phase -> -22");
        t.check(exports::pm_count(owner) == 2 && exports::pm_count(other) == 1, "w2: pm records per owner");
        t.check(registry::release_all(owner), "w2: failed init releases pm hooks");
        t.check(exports::pm_count(owner) == 0 && exports::pm_count(other) == 1, "w2: only the failing owner's hooks removed");
        t.check(registry::release_all(other) && exports::pm_count(other) == 0, "w2: second owner released");

        // v4l2: a failed init unregisters the camera.
        let vreg: sys::V4l2RegisterFn = core::mem::transmute(exports::lookup("kapi_v4l2_register").unwrap());
        let n0 = crate::syscall::v4l2::camera_count();
        t.check(vreg(owner, &KT_CAM_OPS, 0x7e58) == 0, "w2: v4l2_register ok");
        t.check(registry::release_all(owner) && crate::syscall::v4l2::camera_count() == n0, "w2: failed init releases the camera");

        // What cannot be taken back keeps the slot mapped (leak-safe), and the record stays: an irq whose handle the owner
        // does not hold. A kthread that has left the module's code, hwrng (hwrng_release, 8d037f78f) and usb_class (torn
        // down by pre_exit) are released, so their records are dropped.
        for k in [RegKind::IRQ, RegKind::HWRNG, RegKind::KTHREAD, RegKind::USB_CLASS] {
            registry::note_registration(owner, k, 1);
        }
        let all_gone = registry::release_all(owner);
        let (mut irq_left, mut kth_left, mut hw_left, mut usb_left) = (false, false, false, false);
        registry::registrations(owner, &mut |k, _| match k {
            RegKind::IRQ => irq_left = true, RegKind::KTHREAD => kth_left = true,
            RegKind::HWRNG => hw_left = true, RegKind::USB_CLASS => usb_left = true, _ => {}
        });
        t.check(!all_gone && registry::reg_count(owner) == 1 && irq_left, "w2: irq stays recorded");
        t.check(!hw_left && !usb_left && !kth_left, "w2: hwrng/usb_class/kthread records released");
        registry::remove(owner);

        // A failed init whose thread runs: it is told to stop, waited for, and its record goes.
        let kowner = KmodId(60012);
        let _g3 = crate::kmod::gate::create(kowner);
        let spawn: sys::KthreadSpawnFn = core::mem::transmute(exports::lookup("kapi_kthread_spawn").unwrap());
        W2_KTH.store(0, Ordering::SeqCst);
        let nm = b"ktest-w2-kth";
        t.check(spawn(nm.as_ptr(), nm.len(), w2_kthread, core::ptr::null_mut(), kowner) > 0, "w2: kthread_spawn ok");
        let end = now() + 5_000_000_000;
        while W2_KTH.load(Ordering::SeqCst) == 0 && now() < end { kthread::msleep(1); }
        t.check(W2_KTH.load(Ordering::SeqCst) == 1 && registry::reg_count(kowner) == 1, "w2: kthread runs and is recorded");
        t.check(registry::release_all(kowner), "w2: failed init releases a running kthread");
        t.check(W2_KTH.load(Ordering::SeqCst) == 2 && registry::reg_count(kowner) == 0, "w2: the kthread has ended, record gone");
        registry::remove(kowner);
        crate::kmod::gate::remove(kowner);

        // Threads that do not stop: one wait for all of them, and nothing else is taken from them.
        let downer = KmodId(60031);
        let _g4 = crate::kmod::gate::create(downer);
        let nm = b"ktest-w2-deaf";
        W2_DEAF_END.store(0, Ordering::SeqCst);
        t.check(treg(downer, kt_w2_tick, 5) == 0, "w2: tick_register before the deaf threads");
        t.check((0..2).all(|_| spawn(nm.as_ptr(), nm.len(), w2_deaf, core::ptr::null_mut(), downer) > 0), "w2: two deaf threads spawned");
        let end = now() + 5_000_000_000;
        while W2_DEAF.load(Ordering::SeqCst) < 2 && now() < end { kthread::msleep(1); }
        let t0 = now();
        let gone = registry::release_all(downer);
        let ms = (now() - t0) / 1_000_000;
        t.check(!gone && registry::reg_count(downer) == 3, "w2: threads that do not stop keep every record");
        t.check((4500..9500).contains(&ms), &format!("w2: two threads that do not stop cost one wait ({} ms)", ms));
        W2_DEAF_END.store(1, Ordering::SeqCst);
        let end = now() + 5_000_000_000;
        while W2_DEAF.load(Ordering::SeqCst) != 0 && now() < end { kthread::msleep(1); }
        t.check(registry::release_all(downer) && registry::reg_count(downer) == 0, "w2: released once the threads have ended");
        registry::remove(downer);
        crate::kmod::gate::remove(downer);

        // An object registered before the thread that uses it is still there while the thread stops.
        let uowner = KmodId(60032);
        let _g5 = crate::kmod::gate::create(uowner);
        let ticks = usb::class::tick_count();
        W2_SAW.store(0, Ordering::SeqCst);
        t.check(treg(uowner, kt_w2_tick, 5) == 0, "w2: tick_register before its user");
        t.check(spawn(nm.as_ptr(), nm.len(), w2_user, ticks as *mut u8, uowner) > 0, "w2: user thread spawned");
        // Released before it has started, it would find the gate closed and never look.
        let end = now() + 5_000_000_000;
        while W2_SAW.load(Ordering::SeqCst) == 0 && now() < end { kthread::msleep(1); }
        t.check(W2_SAW.load(Ordering::SeqCst) == 3, "w2: user thread runs");
        t.check(registry::release_all(uowner), "w2: failed init with an object and its user thread");
        t.check(W2_SAW.load(Ordering::SeqCst) == 1, "w2: the object was there while the thread stopped");
        t.check(usb::class::tick_count() == ticks, "w2: the object is gone afterwards");
        registry::remove(uowner);
        crate::kmod::gate::remove(uowner);

        // virt_to_phys: HHDM yes, module window and kernel statics no.
        static PROBE: u8 = 0;
        let phys = mm::virt_to_phys(core::ptr::addr_of!(KT_TICKS) as usize);
        let _ = phys;
        let v2p: sys::VirtToPhysFn = core::mem::transmute(exports::lookup("kapi_virt_to_phys").unwrap());
        t.check(v2p(mm::kmodwin::BASE + 0x1000) == u64::MAX, "w2: virt_to_phys refuses a module-window address");
        t.check(v2p(0) == u64::MAX, "w2: virt_to_phys refuses a low address");
        let page = mm::phys_to_virt(0x1000);
        t.check(v2p(page) == 0x1000, "w2: virt_to_phys of an HHDM address");
        let _ = &PROBE;
    }
    // W2-1 session 2: the remaining common exports (bad arguments and a few real round trips).
    unsafe {
        let f = |n: &str| exports::lookup(n).unwrap_or_else(|| { say!("missing export {}", n); 0 });
        t.check(f("kapi_ioremap") != 0 && f("kapi_proc_prime") != 0, "w2b: exports present");
        let ior: sys::IoremapFn = core::mem::transmute(f("kapi_ioremap"));
        t.check(ior(0xfee0_0000, 0, 0) == 0 && ior(0xfee0_0000, 4096, 9) == 0, "w2b: ioremap zero len / bad cache refused");
        let mnew: sys::MutexNewFn = core::mem::transmute(f("kapi_mutex_new"));
        let mlock: sys::WaitNotifyFn = core::mem::transmute(f("kapi_mutex_lock"));
        let munlock: sys::WaitNotifyFn = core::mem::transmute(f("kapi_mutex_unlock"));
        mlock(0); munlock(0);
        let m = mnew(b"kt".as_ptr(), 2);
        t.check(m != 0, "w2b: mutex_new");
        mlock(m); munlock(m);
        let snew: sys::SemNewFn = core::mem::transmute(f("kapi_sem_new"));
        let sdown: sys::WaitTimeoutFn = core::mem::transmute(f("kapi_sem_down_timeout"));
        let sup: sys::WaitNotifyFn = core::mem::transmute(f("kapi_sem_up"));
        t.check(!sdown(0, 1000), "w2b: sem_down_timeout on a null handle is false");
        let sm = snew(1);
        t.check(sdown(sm, 0) && !sdown(sm, 1000), "w2b: sem takes its one permit then times out");
        sup(sm);
        t.check(sdown(sm, 0), "w2b: sem_up gives the permit back");
        let hnew: sys::HrtimerNewFn = core::mem::transmute(f("kapi_hrtimer_new"));
        t.check(hnew(None, 0, true) == 0, "w2b: hrtimer_new null callback refused");
        let rf: sys::RandomFillFn = core::mem::transmute(f("kapi_random_fill"));
        rf(core::ptr::null_mut(), 8);
        let mut rb = [0u8; 32];
        rf(rb.as_mut_ptr(), 32);
        t.check(rb.iter().any(|b| *b != 0), "w2b: random_fill fills");
        let cfu: sys::CopyFromUserFn = core::mem::transmute(f("kapi_copy_from_user"));
        let ctu: sys::CopyToUserFn = core::mem::transmute(f("kapi_copy_to_user"));
        t.check(cfu(core::ptr::null_mut(), 0x1000, 4) == -22 && ctu(0x1000, core::ptr::null(), 4) == -22, "w2b: copy_user null kernel side is -EINVAL");
        t.check(cfu(rb.as_mut_ptr(), usize::MAX - 8, 16) == -14 && ctu(0, rb.as_ptr(), 4) == -14, "w2b: copy_user bad user range is -EFAULT");
        let scan: sys::PciScanFn = core::mem::transmute(f("kapi_pci_scan"));
        let mut d = core::mem::zeroed::<kmod_abi::KPciDev>();
        t.check(scan(0, core::ptr::null_mut()) == -22 && scan(u32::MAX, &mut d) == -19, "w2b: pci_scan bad out / past the end");
        let msix: sys::IrqRequestMsixFn = core::mem::transmute(f("kapi_irq_request_msix"));
        extern "C" fn nop(_: usize) -> u32 { 0 }
        t.check(msix(KmodId(60011), 0x00ff_0000, 0, nop, 0) < 0, "w2b: irq_request_msix on a missing device fails");
        let fwr: sys::FwRequestFn = core::mem::transmute(f("kapi_fw_request"));
        let (mut n, mut p) = (0usize, core::ptr::null::<u8>());
        t.check(fwr(core::ptr::null(), 0, 0, &mut n, &mut p) == 0 && fwr(b"x".as_ptr(), 1, 0, core::ptr::null_mut(), &mut p) == 0, "w2b: fw_request bad args");
        let sp: sys::SecretPeekFn = core::mem::transmute(f("kapi_secret_peek"));
        let mut sb = [0u8; 8];
        t.check(sp(KmodId(60012), b"wifi".as_ptr(), 4, sb.as_mut_ptr(), 8) == -1, "w2b: secret_peek refused without a netdev registration");
        let ees: sys::ExtEventStatsFn = core::mem::transmute(f("kapi_ext_event_stats"));
        let mut o = [0u64; 2];
        t.check(ees(core::ptr::null_mut()) == -22 && ees(o.as_mut_ptr()) == 0, "w2b: ext_event_stats");
        let pp: sys::ProcPrimeFn = core::mem::transmute(f("kapi_proc_prime"));
        t.check(pp(core::ptr::null_mut(), 8) == -22 && pp(sb.as_mut_ptr(), 0) <= 0, "w2b: proc_prime bad args");
    }
    // pm2: suspend order is INPUT, GPU, NET, BLOCK, USB, PCI.
    let steps = crate::pm2::suspend_steps();
    let pos = |n: &str| steps.iter().position(|s| s.name == n);
    t.check(matches!((pos("i915"), pos("e1000e"), pos("block"), pos("xhci"), pos("pci")),
        (Some(a), Some(b), Some(c), Some(d), Some(e)) if a < b && b < c && c < d && d < e), "w2: pm2 suspend order i915<e1000e<block<xhci<pci");
}

fn kmodkapi_l7a(t: &mut T) {
    use crate::kmod::exports;
    use kmod_abi::{sys, KmodDevId, KmodId, BUS_PCI, BUS_USB};
    macro_rules! sym { ($n:literal, $ty:ty) => {{
        let a = exports::lookup($n);
        t.check(a.is_some(), concat!($n, " in KSYMTAB"));
        match a { Some(a) => unsafe { core::mem::transmute::<usize, $ty>(a) }, None => return }
    }}; }
    let vreg = sym!("kapi_v4l2_register", sys::V4l2RegisterFn);
    let treg = sym!("kapi_tick_register", sys::TickRegisterFn);
    let creg = sym!("kapi_usb_class_register", sys::UsbClassRegisterFn);
    let (uctrl, ualt, ucfg) = (sym!("kapi_usb_ctrl", sys::UsbCtrlFn), sym!("kapi_usb_set_alt", sys::UsbSetAltFn),
                               sym!("kapi_usb_cfg", sys::UsbCfgFn));
    let (uopen, usub, urap, ucls) = (sym!("kapi_usb_isoch_open", sys::UsbIsochOpenFn), sym!("kapi_usb_isoch_submit", sys::UsbIsochSubmitFn),
                                     sym!("kapi_usb_isoch_reap", sys::UsbIsochReapFn), sym!("kapi_usb_isoch_close", sys::UsbIsochCloseFn));
    let owner = KmodId(60003);
    let _g7 = crate::kmod::gate::create(owner);
    unsafe {
        // v4l2: bad table, then a good one that must show up (and go away again).
        t.check(vreg(owner, core::ptr::null(), 1) == -22, "v4l2_register null ops -> -22");
        let n0 = crate::syscall::v4l2::camera_count();
        t.check(vreg(owner, &KT_CAM_OPS, 0x7e57) == 0, "v4l2_register ok");
        t.check(crate::syscall::v4l2::camera_count() == n0 + 1, "camera count +1");
        let mut seen = false;
        crate::kmod::registry::registrations(owner, &mut |k, _| if k == kmod_abi::RegKind::V4L2 { seen = true });
        t.check(seen, "V4L2 registration recorded");
        crate::syscall::v4l2::unregister_camera(0x7e57);
        t.check(crate::syscall::v4l2::camera_count() == n0, "camera count restored after unregister");

        // tick callbacks run on every usb::class::tick.
        let tc = usb::class::tick_count();
        t.check(treg(owner, kt_tick, 3) == 0, "tick_register ok");
        t.check(usb::class::tick_count() == tc + 1, "tick count +1");
        // The timer interrupt runs the same list: it can add a call of its own, or hold the list so that this call is
        // skipped. A callback that runs twice per tick never shows a single 3.
        let mut once = false;
        for _ in 0..50 {
            let b = KT_TICKS.load(Ordering::SeqCst);
            usb::class::tick();
            let d = KT_TICKS.load(Ordering::SeqCst) - b;
            if d % 3 != 0 { break; }
            if d == 3 { once = true; break; }
        }
        t.check(once, "tick callback ran once with its ctx");

        // usb class: argument checks, then a vendor-class driver that matches a synthetic config.
        let id = |bus, a, b, class, mask| KmodDevId { bus, a, b, c: 0, class, class_mask: mask };
        let pci_only = [id(BUS_PCI, 1, 2, 0, 0)];
        t.check(creg(owner, core::ptr::null(), 1, kt_probe_no, None, 0) == -22, "usb_class_register null ids -> -22");
        t.check(creg(owner, pci_only.as_ptr(), 1, kt_probe_no, None, 0) == -22, "usb_class_register without a USB id -> -22");
        // device descriptor stand-in: one interface, class 0xDE sub 0xAD proto 0xBE
        let cfg: [u8; 9] = [9, 4, 0, 0, 0, 0xDE, 0xAD, 0xBE, 0];
        let uvc_cfg: [u8; 9] = [9, 4, 1, 0, 0, 0x0E, 0x02, 0x00, 0];
        t.check(usb::class::wants(&cfg, 0xdead, 0xbeef).is_none(), "vendor interface unwanted before register");
        #[cfg(feature = "drv-usb-video-class")]
        t.check(usb::class::wants(&uvc_cfg, 0x1234, 0x5678) == Some(0x0E), "built-in table wants video streaming");
        #[cfg(not(feature = "drv-usb-video-class"))]
        t.check(usb::class::wants(&uvc_cfg, 0x1234, 0x5678).is_none(), "no built-in video driver: video streaming unwanted");
        t.check(usb::class::wants(&[9, 4, 0, 0, 0, 0x0E, 0x01, 0, 0], 1, 2).is_none(), "video control alone unwanted");
        let ids = [id(BUS_USB, 0xdead, 0xbeef, 0xDE_AD_00, 0xFF_FF_00)];
        t.check(creg(owner, ids.as_ptr(), 1, kt_probe_no, None, 0) == 0, "usb_class_register ok");
        t.check(usb::class::wants(&cfg, 0xdead, 0xbeef) == Some(0xDE), "registered driver wants its interface");
        t.check(usb::class::wants(&cfg, 0xdead, 0x0001).is_none(), "pid mismatch unwanted");
        let mut seen = false;
        crate::kmod::registry::registrations(owner, &mut |k, _| if k == kmod_abi::RegKind::USB_CLASS { seen = true });
        t.check(seen, "USB_CLASS registration recorded");
        // L7b: handle-based USB calls reject handles nobody owns.
        let setup = kmod_abi::KUsbSetup { request_type: 0x80, request: 6, value: 0x0100, index: 0, length: 4 };
        let mut b4 = [0u8; 4];
        t.check(uctrl(0xdead, &setup, b4.as_mut_ptr(), 4, 100) == -19, "usb_ctrl bad handle -> -19");
        t.check(uctrl(0xdead, core::ptr::null(), b4.as_mut_ptr(), 4, 100) == -22, "usb_ctrl null setup -> -22");
        t.check(uctrl(0xdead, &setup, b4.as_mut_ptr(), 2, 100) == -22, "usb_ctrl short buffer -> -22");
        t.check(ualt(0xdead, 1, 1) == -19, "usb_set_alt bad handle -> -19");
        t.check(ucfg(0xdead, b4.as_mut_ptr(), 4) == -19, "usb_cfg bad handle -> -19");
        t.check(uopen(0xdead, 1, 1, 0x81, 4096, 64, true) == -19, "usb_isoch_open bad handle -> -19");
        t.check(usub(0xdead) == 2, "usb_isoch_submit bad pipe -> gone");
        t.check(urap(0xdead, b4.as_mut_ptr(), 4) == -11, "usb_isoch_reap bad pipe -> -11");
        ucls(0xdead);
        t.check(exports::usb_claimed() == 0 && exports::usb_pipes() == 0, "no handles leaked");
    }
}

fn kmodkapi_l6a(t: &mut T) {
    use crate::kmod::exports;
    use kmod_abi::{sys, KNetifOps, KPciDev, KmodId};
    macro_rules! sym { ($n:literal, $ty:ty) => {{
        let a = exports::lookup($n);
        t.check(a.is_some(), concat!($n, " in KSYMTAB"));
        match a { Some(a) => unsafe { core::mem::transmute::<usize, $ty>(a) }, None => return }
    }}; }
    let find = sym!("kapi_pci_find", sys::PciFindFn);
    let enable = sym!("kapi_pci_enable", sys::PciEnableFn);
    let cap = sym!("kapi_pci_find_cap", sys::PciFindCapFn);
    let msi = sym!("kapi_irq_request_msi", sys::IrqRequestMsiFn);
    let line = sym!("kapi_irq_request_line", sys::IrqRequestLineFn);
    let wnew = sym!("kapi_wait_new", sys::WaitNewFn);
    let wto = sym!("kapi_wait_timeout", sys::WaitTimeoutFn);
    let wnot = sym!("kapi_wait_notify", sys::WaitNotifyFn);
    let nreg = sym!("kapi_netdev_register", sys::NetdevRegisterFn);
    let rxall = sym!("kapi_netdev_set_rx_all", sys::NetdevSetRxAllFn);
    let kick = sym!("kapi_netdev_kick", sys::NetdevKickFn);
    let sreg = sym!("kapi_snd_register", sys::SndRegisterFn);
    let kirq = sym!("kapi_netdev_kick_from_irq", sys::NetdevKickFn);
    let pmr = sym!("kapi_pm_register", sys::PmRegisterFn);
    let owner = KmodId(60002);
    unsafe {
        // PCI: an Intel/virtio function has a PM or PCIe capability on most machines; at least
        // the capability list walk must agree with the config-space status bit.
        let mut d = KPciDev::default();
        let mut rc = find(0x8086, 0xffff, 0, &mut d);
        if rc != 0 { rc = find(0x1af4, 0xffff, 0, &mut d); }
        if rc == 0 {
            t.check(enable(d.bdf, true) == 0, "pci_enable ok");
            t.check(kapi_cfg(d.bdf, 4) & 6 == 6, "pci_enable set memory + bus master");
            let has_list = kapi_cfg(d.bdf, 6) & 0x10 != 0;
            let c = cap(d.bdf, 0x05);
            let p = cap(d.bdf, 0x01);
            t.check(has_list || (c == 0 && p == 0), "find_cap consistent with the capability-list bit");
            t.check(cap(d.bdf, 0x7e) == 0, "find_cap absent id -> 0");
            let l = line(owner, d.bdf, kt_irq, 0);
            t.check(l >= -95 && l != -22, &format!("irq_request_line returns a line or an errno ({})", l));
        } else { t.skip("no PCI device for pci_enable"); }
        t.check(enable(0x00ff_ff00 | 7, false) == -19, "pci_enable absent function -> -19");
        t.check(cap(0x00ff_ff00 | 7, 0x01) == 0, "find_cap absent function -> 0");
        t.check(msi(owner, 0x00ff_ff00 | 7, kt_irq, 0) < 0, "irq_request_msi absent function fails");

        // Wait queue: timeout expires, a notify before the wait is seen by it, a notify during wakes it.
        let w = wnew();
        t.check(w != 0, "wait_new handle");
        let t0 = sched::monotonic_ns();
        t.check(!wto(w, 20_000_000), "wait_timeout expires without an event");
        t.check(sched::monotonic_ns() - t0 >= 15_000_000, "wait_timeout slept");
        wnot(w);
        t.check(wto(w, 1_000_000), "event before the wait is delivered");
        t.check(!wto(w, 1_000_000), "event is consumed once");
        KT_WAKES.store(0, Ordering::SeqCst);
        let h = w;
        let th = kthread::spawn("kt-wait", move || { sched::kthread::msleep(30); wnot(h); KT_WAKES.store(1, Ordering::SeqCst); });
        t.check(th.is_some(), "spawn notifier");
        t.check(wto(w, 2_000_000_000), "notify from another thread wakes the waiter");
        wnot(0);
        t.check(!wto(0, 1), "wait on a null handle -> false");

        // Netdev: register after boot, daemon-visible through the registry.
        let ops: &'static KNetifOps = alloc::boxed::Box::leak(alloc::boxed::Box::new(KNetifOps {
            send: kt_nsend, tx_ready: kt_ntrue, recv: kt_nrecv, rx_rearm: kt_nfalse, rx_irq_driven: kt_nfalse,
            mac: kt_nmac, link: kt_nlink, link_gen: kt_ngen, info: kt_ninfo, driver_name: kt_nname,
        }));
        t.check(nreg(owner, 0, b"Bad".as_ptr(), 3, ops, 0) == -22, "netdev_register bad prefix -> -22");
        t.check(nreg(owner, 0, b"ktn".as_ptr(), 3, core::ptr::null(), 0) == -22, "netdev_register null ops -> -22");
        { t.check(sreg(owner, core::ptr::null(), 0) == -22, "snd_register null ops -> -22"); }
        let before = drivers::netdev::count();
        let id = nreg(owner, 0, b"ktn".as_ptr(), 3, ops, 5);
        if id < 0 { say!("kmodkapi: netdev_register -> {} (table full?)", id); }
        else {
            t.check(drivers::netdev::count() == before + 1, "netdev count +1");
            let n = drivers::netdev::get(id as usize);
            t.check(n.map_or(false, |n| n.name() == "ktn0" && n.driver() == "kt-nic"), "netif ktn0 / driver kt-nic");
            if let Some(n) = n {
                let b = KT_NIF_SENT.load(Ordering::SeqCst); // the net daemon may send (DHCP) on it too
                t.check(n.send(&[0u8; 60]) && KT_NIF_SENT.load(Ordering::SeqCst).wrapping_sub(b) >= 60, "send goes through the module op");
                t.check(n.mac() == Some([2, 0x4b, 0x54, 0, 0, 1]), "mac");
                t.check(n.link() == (true, 1000, true) && n.link_generation() == 7, "link + link_gen");
                t.check(n.recv(&mut [0u8; 64]).is_none() && n.tx_ready() && !n.rx_irq_driven(), "recv none / tx_ready / rx_irq");
                let mut s = String::new(); n.info_lines(&mut s);
                t.check(s.contains("driver: ktest"), "info lines");
                t.check(!n.rx_all(true), "a module that can't take every frame");
                t.check(id == 0 || rxall(owner, 0, kt_rxall) != 0, "netdev_set_rx_all of another's netif is refused");
                t.check(rxall(owner, id as u32, kt_rxall) == 0 && n.rx_all(true) && !n.rx_all(false), "rx_all goes through the module op");
            }
            let mut seen = false;
            crate::kmod::registry::registrations(owner, &mut |k, _| if k == kmod_abi::RegKind::NETDEV { seen = true });
            t.check(seen, "NETDEV registration recorded");
        }
        kick(); kirq();
        t.check(true, "netdev kick / kick_from_irq callable");
        if id >= 0 {
            // Unregister: the slot reads as absent, then a re-registration reuses it with the next generation and the same name.
            let g0 = drivers::netdev::slot_state(id as usize).0;
            crate::kmod::exports::netdev_unregister(id as u64);
            t.check(drivers::netdev::get(id as usize).is_none() && drivers::netdev::by_name("ktn0").is_none(), "netdev unregister: get/by_name None");
            t.check(drivers::netdev::slot_state(id as usize) == (g0, false), "netdev unregister: slot dead, same gen");
            let id2 = nreg(owner, 0, b"ktn".as_ptr(), 3, ops, 5);
            t.check(id2 == id, "netdev re-register reuses the slot id");
            t.check(drivers::netdev::slot_state(id as usize) == (g0 + 1, true), "netdev re-register: gen + 1, live");
            t.check(drivers::netdev::get(id as usize).map_or(false, |n| n.name() == "ktn0"), "netdev re-register keeps the name");
            crate::kmod::exports::netdev_unregister(id as u64);
            t.check(drivers::netdev::get(id as usize).is_none(), "netdev unregister again: absent");
        }

        // PM hooks
        t.check(exports::pm_count(owner) == 0, "no pm hooks before register");
        t.check(pmr(owner, Some(kt_pm_ok), Some(kt_pm_err), None, 3) == 0, "pm_register ok");
        t.check(pmr(owner, None, None, None, 0) == 0, "pm_register twice -> ok (hooks are a list)");
        let mine = exports::pm_mods(kmod_abi::pm_phase::NET).into_iter().find(|m| m.owner == owner && m.ops.suspend.is_some());
        t.check(mine.is_some(), "pm hook table listed in the NET phase");
        if let Some(m) = mine {
            t.check(matches!(exports::pm_run(&m, exports::PmOp::Suspend), Some(Ok(ref s)) if s == "pm ok") && KT_PM.load(Ordering::SeqCst) == 3, "pm suspend hook ok");
            t.check(matches!(exports::pm_run(&m, exports::PmOp::Resume), Some(Err(ref s)) if s == "pm bad"), "pm resume hook error");
            t.check(exports::pm_run(&m, exports::PmOp::Shutdown).is_none(), "absent shutdown hook -> None");
        }
        crate::kmod::registry::release_all(owner);
        t.check(exports::pm_count(owner) == 0, "pm hooks released with the owner");
    }
}

fn kapi_cfg(bdf: u32, off: u16) -> u32 {
    let f = exports_cfg();
    unsafe { f(bdf, off, 2) }
}
fn exports_cfg() -> kmod_abi::sys::PciCfgReadFn {
    unsafe { core::mem::transmute::<usize, kmod_abi::sys::PciCfgReadFn>(crate::kmod::exports::lookup("kapi_pci_cfg_read").unwrap_or(0)) }
}

fn t_kmodload() -> T {
    use crate::kmod::{self, exports, registry, KmodErr, Source};
    use kmod_elf::ElfErr;
    use mm::kmodwin;
    let mut t = T::new("kmodload");
    if !kmod::window_ok() { t.check(false, "module window initialised"); return t; }
    #[cfg(target_arch = "x86_64")]
    const M: u16 = 62;
    #[cfg(target_arch = "aarch64")]
    const M: u16 = 183;
    let bid = kmod::buildid::build_id();
    let slot_a = (kmodwin::BASE + kmodwin::TEST_SLOT_OFF) as u64;
    let slot_b = slot_a + kmodwin::SLOT_ALIGN as u64;
    let base_pages = kmodwin::present_pages();
    let ping = exports::lookup("kapi_ktest_ping");
    t.check(ping.is_some(), "kapi_ktest_ping found by KSYMTAB walk");
    let ping = ping.unwrap_or(0) as u64;
    t.check(exports::ksymtab().len() == exports::NEXPORTS, "ksymtab length == NEXPORTS (the sum of all tables)");

    // positive
    let tc = kmod_elf::text_tailcall(M, ping);
    let rodata = *b"kmodload-rodata!";
    let ok_img = kmod_elf::synth(M, bid, slot_a, "kt_ok", &tc, &rodata, &[1, 2, 3, 4], 64);
    let c0 = exports::ping_state().0;
    let id = kmod::load_image(&ok_img, Source::Ktest);
    t.check(id.is_ok(), "load_image Ok");
    let id = id.unwrap_or(kmod_abi::KmodId(0));
    // The image has three segments (header and rodata, text, data and bss) of less than a page each.
    let mapped = kmodwin::present_pages();
    t.check(mapped == base_pages + 3, &format!("the module maps its 3 pages and no more ({} -> {})", base_pages, mapped));
    let (c1, own, csz, abi, _cl) = exports::ping_state();
    t.check(c1 == c0 + 1, "init ran once (ping +1)");
    t.check(own == id.0 && csz as usize == core::mem::size_of::<kmod_abi::KmodCtx>() && abi == kmod_abi::KMOD_ABI_VERSION, "init got the right ctx (owner, size, ABI version)");
    let mut live = false;
    kmod::for_each(&mut |m| { if kmod::name_str(&m.name) == "kt_ok" && m.id == id && m.state == kmod::State::Live { live = true; } });
    t.check(live, "registry: kt_ok Live");
    {
        // A shrinker of a module: called through its gate, gone after its unregister.
        use core::sync::atomic::Ordering::SeqCst;
        use kmod_fs::abi::{KShrinkCtl, KShrinkOps, KShrinkStat, KSHRINK_SLAB};
        static SEEN: AtomicU32 = AtomicU32::new(0);
        extern "C" fn count(_: usize) -> usize { 0 }
        extern "C" fn scan(ctx: usize, c: *const KShrinkCtl, out: *mut KShrinkStat) {
            let c = unsafe { &*c };
            if ctx == 77 && c.level == KSHRINK_SLAB && c.pressure == 0 { SEEN.fetch_add(1, SeqCst); }
            unsafe { (*out).objs = 5; }
        }
        let mut o = KShrinkOps { size: core::mem::size_of::<KShrinkOps>() as u32, levels: KSHRINK_SLAB, order: 2, _pad: 0, count: Some(count), scan: Some(scan) };
        let n0 = SEEN.load(SeqCst);
        let run = || mm::shrink::shrink_all(mm::shrink::DROP_SLAB, mm::shrink::Reason::DropCaches, 0).objs;
        let h = exports::kapi_shrinker_register(id, b"kt_ok".as_ptr(), 5, &o, 77);
        let objs = run();
        t.check(h > 0 && SEEN.load(SeqCst) == n0 + 1 && objs >= 5, "shrinker of a module runs");
        t.check(exports::kapi_shrinker_unregister(h) == 0 && exports::kapi_shrinker_unregister(h) == -2, "shrinker unregisters once");
        run();
        t.check(SEEN.load(SeqCst) == n0 + 1, "and is not called again");
        t.check(exports::kapi_shrinker_register(kmod_abi::KmodId(0), b"x".as_ptr(), 1, &o, 0) == -19, "shrinker without a module is ENODEV");
        let mut hs = [0i64; 32];
        let mut n = 0;
        let full = loop {
            let h = exports::kapi_shrinker_register(id, b"kt_ok".as_ptr(), 5, &o, 78);
            if h <= 0 || n == hs.len() { break h; }
            hs[n] = h;
            n += 1;
        };
        t.check(full == -28 && n > 0, "shrinker for a full table is ENOSPC");
        t.check(hs[..n].iter().all(|&h| exports::kapi_shrinker_unregister(h) == 0), "and those before it are registered");
        o.levels = 4;
        t.check(exports::kapi_shrinker_register(id, b"x".as_ptr(), 1, &o, 0) == -22, "shrinker with an unknown level is EINVAL");
        t.check(registry::reg_count(id) == 0, "nothing stays registered");
    }
    let hdr_init = kmod_abi::KmodHeader::from_bytes(unsafe { core::slice::from_raw_parts(slot_a as *const u8, 128) });
    let init_va = hdr_init.map_or(0, |h| h.init as usize);
    let f: extern "C" fn(*const kmod_abi::KmodCtx) -> i32 = unsafe { core::mem::transmute(init_va) };
    let cx = kmod_abi::KmodCtx { ctx_size: core::mem::size_of::<kmod_abi::KmodCtx>() as u32, abi_version: kmod_abi::KMOD_ABI_VERSION, owner: id, _pad: 0, _pad2: 0,
        cmdline: core::ptr::null(), cmdline_len: 0, params: core::ptr::null(), params_len: 0 };
    t.check(f(&cx) == 42 + id.0 as i32, "init re-call returns 42 + owner");
    let ro = unsafe { core::slice::from_raw_parts((slot_a as usize + 128) as *const u8, rodata.len()) };
    t.check(ro == rodata, "rodata reads back through the window");

    // W^X over every present window page
    let root = mm::paging::get_kernel_root();
    let (mut n, mut bad_wx, mut bad_ux, mut nx, mut nw) = (0, 0, 0, 0, 0);
    let mut va = kmodwin::BASE;
    let end = kmodwin::BASE + kmodwin::SIZE;
    while va < end {
        let p = mm::paging::leaf_pte(root, va);
        if p != 0 {
            n += 1;
            #[cfg(target_arch = "x86_64")]
            { let (w, x, u) = (p & 2 != 0, p >> 63 == 0, p & 4 != 0); if w && x { bad_wx += 1; } if u { bad_ux += 1; } if x { nx += 1; } if w { nw += 1; } }
            #[cfg(target_arch = "aarch64")]
            { let (w, x) = (p & (1 << 7) == 0, p & (1 << 53) == 0); if w && x { bad_wx += 1; } if p & (1 << 54) == 0 { bad_ux += 1; } if x { nx += 1; } if w { nw += 1; } }
        }
        va += if p != 0 { 4096 } else { kmodwin::SLOT_ALIGN };
    }
    t.check(n > 0 && nx >= 1 && nw >= 1, "module has executable and writable pages");
    t.check(bad_wx == 0, "no page is W+X");
    #[cfg(target_arch = "x86_64")]
    t.check(bad_ux == 0, "no page is USER");
    #[cfg(target_arch = "aarch64")]
    t.check(bad_ux == 0, "every page is UXN");

    // cross-CPU instruction fetch
    if sched::active_cpu_count() >= 2 {
        static XR: AtomicU32 = AtomicU32::new(0);
        static XCPU: AtomicU32 = AtomicU32::new(99);
        XR.store(0, Ordering::SeqCst);
        let owner = id;
        let th = kthread::spawn("kmodx", move || {
            let me = sched::current_pid();
            let _ = sched::cred::sched_setaffinity(me, Some(2));
            let mut tries = 0;
            while unsafe { sched::cpu_id() } != 1 && tries < 200 { kthread::msleep(2); tries += 1; }
            XCPU.store(unsafe { sched::cpu_id() } as u32, Ordering::SeqCst);
            let cx = kmod_abi::KmodCtx { ctx_size: core::mem::size_of::<kmod_abi::KmodCtx>() as u32, abi_version: kmod_abi::KMOD_ABI_VERSION, owner, _pad: 0, _pad2: 0,
                cmdline: core::ptr::null(), cmdline_len: 0, params: core::ptr::null(), params_len: 0 };
            let r = f(&cx);
            XR.store(r as u32, Ordering::SeqCst);
        });
        t.check(th.is_some(), "spawn pinned thread");
        let mut w = 0;
        while XR.load(Ordering::SeqCst) == 0 && w < 500 { kthread::msleep(10); w += 1; }
        t.check(XCPU.load(Ordering::SeqCst) == 1, "thread ran on CPU1");
        t.check(XR.load(Ordering::SeqCst) == 42 + id.0 as u32, "CPU1 executed the new code (42 + owner)");
    } else { say!("kmodload: single CPU, cross-CPU fetch check skipped (use -smp 2)"); }

    // spin hook through the table
    if let (Some(a), Some(b)) = (exports::lookup("kapi_spin_held"), exports::lookup("kapi_spin_held_count")) {
        let sh: extern "C" fn(bool) = unsafe { core::mem::transmute(a) };
        let sc: extern "C" fn() -> u32 = unsafe { core::mem::transmute(b) };
        let h0 = sc();
        sh(true);
        let h1 = sc();
        sh(false);
        t.check(h1 == h0 + 1 && sc() == h0, "kapi_spin_held +1 / -1 via table");
    } else { t.check(false, "spin exports found"); }

    // owner-tagged kthread
    if let Some(a) = exports::lookup("kapi_kthread_spawn") {
        static RAN: AtomicU32 = AtomicU32::new(0);
        extern "C" fn body(p: *mut u8) { RAN.store(p as usize as u32, Ordering::SeqCst); }
        let sp: unsafe extern "C" fn(*const u8, usize, extern "C" fn(*mut u8), *mut u8, kmod_abi::KmodId) -> i64 =
            unsafe { core::mem::transmute(a) };
        let tid = unsafe { sp(b"kmodt".as_ptr(), 5, body, 7usize as *mut u8, id) };
        t.check(tid > 0, "kapi_kthread_spawn returned a tid");
        let mut seen = 0i64;
        registry::registrations(id, &mut |k, h| { if k == kmod_abi::RegKind::KTHREAD { seen = h as i64; } });
        t.check(seen == tid, "registrations yields (Kthread, tid)");
        let mut w = 0;
        while RAN.load(Ordering::SeqCst) != 7 && w < 200 { kthread::msleep(5); w += 1; }
        t.check(RAN.load(Ordering::SeqCst) == 7, "module kthread ran");
    }

    // negatives: each leaves present_pages unchanged
    let pp = kmodwin::present_pages();
    let good = |name: &str, base: u64| kmod_elf::synth(M, bid, base, name, &tc, &rodata, &[0; 8], 0);
    let neg = |t: &mut T, what: &str, img: &[u8], want: fn(&KmodErr) -> bool| {
        let r = kmod::load_image(img, Source::Ktest);
        let ok = matches!(&r, Err(e) if want(e));
        t.check(ok && kmodwin::present_pages() == pp, what);
    };
    let mut i = good("kt_magic", slot_b); i[4096] ^= 0xff;
    neg(&mut t, "bad magic refused", &i, |e| matches!(e, KmodErr::Elf(ElfErr::Magic)));
    let mut i = good("kt_bid", slot_b); i[4096 + 24] ^= 1;
    neg(&mut t, "wrong build-id refused", &i, |e| matches!(e, KmodErr::Elf(ElfErr::BuildId)));
    let mut i = good("kt_wx", slot_b); i[64 + 56 + 4] = 7;
    neg(&mut t, "W+X segment refused", &i, |e| matches!(e, KmodErr::Elf(ElfErr::WplusX)));
    let i = good("kt_out", (kmodwin::BASE + kmodwin::SIZE) as u64);
    neg(&mut t, "slot outside window refused", &i, |e| matches!(e, KmodErr::Elf(_)));
    let i = good("kt_ovl", slot_a);
    neg(&mut t, "overlap with live slot refused", &i, |e| matches!(e, KmodErr::SlotBusy));
    let i = good("kt_ok", slot_b);
    neg(&mut t, "duplicate name refused", &i, |e| matches!(e, KmodErr::Exists));
    let i = good("kt_trunc", slot_b);
    neg(&mut t, "truncated image refused", &i[..200], |e| matches!(e, KmodErr::Elf(_)));

    // failed init with no registrations frees the slot; a retry works
    #[cfg(target_arch = "x86_64")]
    let fail_text: [u8; 6] = [0xb8, 0xfb, 0xff, 0xff, 0xff, 0xc3];
    #[cfg(target_arch = "aarch64")]
    let fail_text: [u8; 8] = [0x80, 0x00, 0x80, 0x12, 0xc0, 0x03, 0x5f, 0xd6];
    let fi = kmod_elf::synth(M, bid, slot_b, "kt_fail", &fail_text, &rodata, &[0; 8], 0);
    for round in 0..2 {
        let r = kmod::load_image(&fi, Source::Ktest);
        t.check(matches!(r, Err(KmodErr::Init(-5))) && kmodwin::present_pages() == pp,
            if round == 0 { "failing init -> Init(-5), pages unmapped" } else { "retry after failure reaches init again" });
    }
    let mut left = false;
    kmod::for_each(&mut |m| { if kmod::name_str(&m.name) == "kt_fail" { left = true; } });
    t.check(!left, "failed module dropped from the registry");
    // The one live module stays; everything else this test loaded is gone again.
    let end_pages = kmodwin::present_pages();
    t.check(end_pages == base_pages + 3, &format!("no window page leaked ({} at the start, 3 of kt_ok, {} now)", base_pages, end_pages));
    t
}

fn t_kva() -> T {
    use mm::kva::{self, CacheMode};
    let mut t = T::new("kva");
    let (live0, pages0, _) = kva::stats();
    let pg = mm::buddy::alloc(0).unwrap();
    let hh = mm::phys_to_virt(pg) as *mut u32;
    for i in 0..1024 { unsafe { hh.add(i).write_volatile(0xA5A5_0000 | i as u32); } }
    let va = kva::ioremap(pg as u64 + 0x10, 64, CacheMode::WriteBack);
    t.check(va.map_or(false, |v| kva::in_window(v) && v & 0xFFF == 0x10), "ioremap returns a window VA with the page offset");
    if let Some(v) = va {
        let p = (v - 0x10) as *const u32;
        t.check((0..1024).all(|i| unsafe { p.add(i).read_volatile() } == 0xA5A5_0000 | i as u32), "ioremap(WB) alias reads what the HHDM wrote");
        unsafe { (p as *mut u32).add(5).write_volatile(0x1234_5678); }
        t.check(unsafe { hh.add(5).read_volatile() } == 0x1234_5678, "write through the alias visible in the HHDM");
        t.check(kva::iounmap(v), "iounmap");
        t.check(!kva::iounmap(v), "double iounmap refused");
    }
    mm::buddy::free(pg, 0);
    // vmap of scattered pages.
    let mut pages = Vec::new();
    let mut spacers = Vec::new();
    for _ in 0..8 { pages.push(mm::buddy::alloc(0).unwrap() as u64); spacers.push(mm::buddy::alloc(0).unwrap()); }
    let contiguous = pages.windows(2).all(|w| w[1] == w[0] + 4096);
    match kva::vmap(&pages, CacheMode::WriteBack) {
        Some(v) => {
            let p = v as *mut u64;
            for i in 0..(8 * 512) { unsafe { p.add(i).write_volatile(i as u64 * 0x9E37_79B9); } }
            let ok = (0..8).all(|pi| {
                let h = mm::phys_to_virt(pages[pi] as usize) as *const u64;
                (0..512).all(|j| unsafe { h.add(j).read_volatile() } == (pi * 512 + j) as u64 * 0x9E37_79B9)
            });
            t.check(ok, &format!("vmap of 8 scattered pages is contiguous (pages physically contiguous: {})", contiguous));
            t.check(kva::vunmap(v), "vunmap");
        }
        None => t.check(false, "vmap"),
    }
    for p in pages { mm::buddy::free(p as usize, 0); }
    for p in spacers { mm::buddy::free(p, 0); }
    // A big mapping (a 64 MiB / 16 MiB buddy block, write-back) and next-fit
    // placement. Real RAM only: no Normal-memory mapping over holes.
    let (blk, order) = match mm::buddy::alloc(14) { Some(p) => (p, 14), None => (mm::buddy::alloc(12).unwrap_or(0), 12) };
    if blk != 0 {
        let len = 4096usize << order;
        let a = now();
        let big = kva::ioremap(blk as u64, len, CacheMode::WriteBack);
        let dt = now() - a;
        t.check(big.is_some(), &format!("ioremap {} MiB ({} ms)", len >> 20, dt / 1_000_000));
        if let Some(b) = big {
            let off = len - (len >> 3);
            unsafe { (mm::phys_to_virt(blk + off) as *mut u64).write_volatile(0xFEED_F00D_1234_5678); }
            t.check(unsafe { ((b + off) as *const u64).read_volatile() } == 0xFEED_F00D_1234_5678,
                "big mapping translates correctly near its end");
            kva::iounmap(b);
            let again = kva::ioremap(blk as u64, 4096, CacheMode::Uncached).unwrap_or(0);
            // A range whose own unmap flush every CPU acked is reused first (its page tables are already
            // there); one whose flush is still outstanding is parked until its ticket completes.
            t.check(again != 0 && kva::in_window(again), "map after a big unmap succeeds (range reused, or parked until its flush completes)");
            kva::iounmap(again);
        }
        mm::buddy::free(blk, order);
    }
    // Unacked shootdown: the frames are parked (never reused), then freed after the next acked unmap.
    {
        let base_parked = kva::parked_frames();
        let mut fr = Vec::new();
        for _ in 0..4 { fr.push(mm::buddy::alloc(0).unwrap()); }
        let blocks: Vec<(usize, usize)> = fr.iter().map(|&p| (p, 0usize)).collect();
        let pgs: Vec<u64> = fr.iter().map(|&p| p as u64).collect();
        let v = kva::vmap(&pgs, CacheMode::WriteBack);
        t.check(v.is_some(), "vmap 4 frames for the parking test");
        kva::set_force_unacked(true);
        let ok = v.map_or(false, |v| kva::unmap_and_free(v, &blocks));
        t.check(ok, "unmap_and_free (unacked)");
        t.check(kva::parked_frames() == base_parked + 4, &format!("unacked: 4 frames parked ({} -> {})", base_parked, kva::parked_frames()));
        // While parked none of them may be handed out again.
        let mut grabbed = Vec::new();
        let mut reused = false;
        for _ in 0..2048 {
            match mm::buddy::alloc(0) { Some(p) => { if fr.contains(&p) { reused = true; } grabbed.push(p); } None => break }
        }
        t.check(!reused, "no parked frame reallocated while parked");
        for p in grabbed { mm::buddy::free(p, 0); }
        // A decoupled free while unacked also parks.
        let extra = mm::buddy::alloc(0).unwrap();
        kva::free_frames(extra, 0, kva::buddy_free);
        t.check(kva::parked_frames() == base_parked + 5, "free_frames joins the parked entry while unacked");
        kva::set_force_unacked(false);
        let probe = mm::buddy::alloc(0).unwrap();
        let w = kva::vmap(&[probe as u64], CacheMode::WriteBack);
        t.check(w.map_or(false, |w| kva::unmap_and_free(w, &[(probe, 0)])), "acked unmap_and_free");
        kva::drain(true); // the earlier unacked ticket may still wait for a slow vCPU's ack: bounded wait
        t.check(kva::parked_frames() == base_parked, "acked shootdown drains the parked frames");
        // Freed again: an unmapped frame can be freed straight away now.
        let q = mm::buddy::alloc(0).unwrap();
        kva::free_frames(q, 0, kva::buddy_free);
        t.check(kva::parked_frames() == base_parked, "free_frames frees at once when acked");
        // An unmap that nobody waited for is over once the CPUs have answered: frees after that neither join it nor leave it there.
        let p = mm::buddy::alloc(0).unwrap();
        kva::set_force_unacked(true);
        let ok = kva::vmap(&[p as u64], CacheMode::WriteBack).map_or(false, |v| kva::unmap_and_free(v, &[(p, 0)]));
        kva::set_force_unacked(false);
        t.check(ok, "unmap to park, then no drain");
        for _ in 0..200 {
            kva::free_frames(mm::buddy::alloc(0).unwrap(), 0, kva::buddy_free);
            if kva::parked_frames() <= base_parked { break; }
            kthread::udelay(1000);
        }
        t.check(kva::parked_frames() <= base_parked, &format!("free_frames releases an unmap that is acknowledged by now ({} -> {})", base_parked, kva::parked_frames()));
    }
    // The newest parked entry stays the last one through drains: frames handed over later are attached to it, and
    // its flush began after all others.
    {
        let base_parked = kva::parked_frames();
        kva::set_hold_parked(true);
        let mut frs = Vec::new();
        for _ in 0..3 {
            let p = mm::buddy::alloc(0).unwrap();
            kva::set_force_unacked(true);
            let ok = kva::vmap(&[p as u64], CacheMode::WriteBack).map_or(false, |v| kva::unmap_and_free(v, &[(p, 0)]));
            kva::set_force_unacked(false);
            t.check(ok, "unmap to park");
            kva::drain(true); // completes nothing: held
            t.check(kva::newest_parked_has(p), "the newest parked entry is last after a drain");
            frs.push(p);
        }
        t.check(kva::parked_frames() == base_parked + 3, "three entries stay parked while held");
        kva::set_hold_parked(false);
        kva::drain(true);
        t.check(kva::parked_frames() == 0 && kva::parked() == 0, "all released after the hold");
        t.check(kva::lost_frames() == 0, "no frame given up");
    }
    let (live1, pages1, _) = kva::stats();
    t.check(live1 == live0 && pages1 == pages0, &format!("no mappings leaked ({} -> {} live)", live0, live1));
    t
}

// ── pci ─────────────────────────────────────────────────────────────────────

fn t_pci() -> T {
    use drivers::pci::{self, PciFunction};
    let mut t = T::new("pci");
    let devs = pci::scan();
    t.check(!devs.is_empty(), &format!("{} functions scanned", devs.len()));
    let mut ok_id = true;
    for d in &devs {
        let f = d.function();
        let legacy = unsafe { pci::pci_read_config_32(d.bus, d.dev, d.func, 0) };
        if f.read32(0) != legacy || f.vendor_id() != d.vendor_id || f.device_id() != d.device_id { ok_id = false; }
    }
    t.check(ok_id, "PciFunction::read32/16 agree with the legacy accessors on every function");
    // Readers on all CPUs at once, through both interfaces: a pair of address and data accesses must not be torn (needs
    // two CPUs to say anything).
    {
        let ids: Arc<Vec<(u8, u8, u8, u32)>> = Arc::new(devs.iter().filter(|d| d.segment == 0)
            .map(|d| (d.bus, d.dev, d.func, d.vendor_id as u32 | (d.device_id as u32) << 16)).collect());
        let (bad, done) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let mut ths = Vec::new();
        for i in 0..4usize {
            let (ids, bad, done) = (ids.clone(), bad.clone(), done.clone());
            ths.extend(kthread::spawn("ktest-pci", move || {
                for n in 0..4000usize {
                    let (b, d, f, id) = ids[(i + n) % ids.len()];
                    let v = if (i + n) % 2 == 0 { unsafe { pci::pci_read_config_32(b, d, f, 0) } } else { PciFunction::new(b, d, f).read32(0) };
                    if v != id { bad.fetch_add(1, Ordering::AcqRel); }
                    if n % 64 == 0 { kthread::cond_resched(); }
                }
                done.fetch_add(1, Ordering::AcqRel);
            }));
        }
        for th in &ths { th.join_timeout(30_000_000_000); }
        t.check(ths.len() == 4 && done.load(Ordering::Acquire) == 4 && bad.load(Ordering::Acquire) == 0,
            &format!("4 threads read config space at once: {} of 16000 reads wrong", bad.load(Ordering::Acquire)));
    }
    // Capabilities of the first virtio device.
    if let Some(d) = devs.iter().find(|d| d.vendor_id == 0x1af4) {
        let f = d.function();
        let caps = f.capabilities();
        say!("pci: {:02x}:{:02x}.{} caps {:?}", d.bus, d.dev, d.func, caps.iter().map(|c| c.0).collect::<Vec<_>>());
        t.check(caps.iter().any(|c| c.0 == pci::cap::VENDOR), "virtio function lists vendor capabilities");
        t.check(f.find_capability(pci::cap::VENDOR).is_some(), "find_capability");
        let s = f.size_bars();
        let mut agree = true;
        for b in &s.bars {
            if !b.io && b.base != 0 {
                let cur = f.bar(b.index).unwrap();
                if cur.base != b.base { agree = false; }
            }
        }
        say!("pci: bars {:?}", s.bars.iter().map(|b| (b.index, b.base, b.size)).collect::<Vec<_>>());
        t.check(!s.bars.is_empty() && agree, "size_bars: sizes found, bases restored");
        t.check(f.command() & pci::CMD_MEMORY != 0, "COMMAND restored (memory decode on)");
        let ext = f.has_extended_config();
        let e0 = f.read32(0x100);
        say!("pci: extended config {} (0x100 = {:#010x}), ext caps {:?}", ext, e0, f.ext_capabilities());
        if ext {
            // The ECAM view of the first dwords must match the legacy view.
            let page = f.ecam_page();
            let via_ecam = unsafe { core::ptr::read_volatile(page as *const u32) };
            t.check(via_ecam == f.read32(0), "ECAM page agrees with legacy config dword 0");
        } else {
            t.check(e0 == 0xFFFF_FFFF, "no ECAM: extended space reads all-ones");
        }
    }
    // Byte write on a scratch register (Interrupt Line) of some function.
    if let Some(d) = devs.iter().find(|d| d.vendor_id == 0x1234 && d.device_id == 0x11e8).or(devs.last()) {
        let f = PciFunction::new(d.bus, d.dev, d.func);
        let orig = f.read8(0x3C);
        let pin = f.read8(0x3D);
        f.write8(0x3C, 0x5A);
        let back = f.read8(0x3C);
        let pin2 = f.read8(0x3D);
        f.write8(0x3C, orig);
        t.check(back == 0x5A && pin == pin2 && f.read8(0x3C) == orig, "write8 hits one byte only (neighbour unchanged), restored");
    }
    #[cfg(target_arch = "x86_64")]
    t.check(PciFunction::new(0, 0, 0).has_extended_config(), "x86_64: ACPI MCFG ECAM available on q35");
    // Extended-capability walk on a PCIe root port (QEMU: -device pcie-root-port).
    match devs.iter().find(|d| d.class == 0x06 && d.subclass == 0x04) {
        Some(rp) => {
            let f = rp.function();
            let ext = f.ext_capabilities();
            say!("pci: root port {:02x}:{:02x}.{} ext caps {:?}", rp.bus, rp.dev, rp.func,
                ext.iter().map(|e| (e.0, e.2)).collect::<Vec<_>>());
            t.check(!ext.is_empty() && ext.iter().all(|e| e.2 >= 0x100 && e.2 < 0x1000)
                && f.find_ext_capability(ext[0].0) == Some(ext[0].2),
                "extended capabilities walked through ECAM");
            let pcie = f.find_capability(pci::cap::PCIE);
            t.check(pcie.is_some(), "root port has a PCIe capability");
        }
        None => say!("pci: no PCIe root port to walk extended caps on (add -device pcie-root-port,chassis=1)"),
    }
    t
}

// ── msi / intx ──────────────────────────────────────────────────────────────

struct EduState { base: usize, irqs: AtomicU32, in_irq_ok: AtomicU32, done: KCompletion, last_status: AtomicU32 }

extern "C" fn edu_handler(ctx: usize) -> drivers::irq::IrqReturn {
    let s = unsafe { &*(ctx as *const EduState) };
    let st = unsafe { ((s.base + 0x24) as *const u32).read_volatile() };
    if st == 0 { return drivers::irq::IrqReturn::None; }
    unsafe { ((s.base + 0x64) as *mut u32).write_volatile(st); }
    s.last_status.store(st, Ordering::Release);
    if irqctx::in_irq() { s.in_irq_ok.fetch_add(1, Ordering::AcqRel); }
    s.irqs.fetch_add(1, Ordering::AcqRel);
    s.done.complete();
    drivers::irq::IrqReturn::Handled
}

fn edu_test(t: &mut T, f: drivers::pci::PciFunction) {
    use drivers::irq;
    f.enable_mem_and_bus_master();
    let (base, size) = match f.map_bar(0, mm::kva::CacheMode::Uncached) { Some(x) => x, None => { t.check(false, "map edu BAR0"); return; } };
    let id = unsafe { (base as *const u32).read_volatile() };
    t.check(id == 0x010000ed, &format!("edu BAR0 ({} KiB, uncached KVA) id {:#x}", size >> 10, id));
    unsafe { ((base + 4) as *mut u32).write_volatile(0x1234_5678); }
    t.check(unsafe { ((base + 4) as *const u32).read_volatile() } == !0x1234_5678u32, "edu liveness register inverts");
    let st = Arc::new(EduState { base, irqs: AtomicU32::new(0), in_irq_ok: AtomicU32::new(0), done: KCompletion::new(), last_status: AtomicU32::new(0) });
    let ctx = Arc::as_ptr(&st) as usize;
    let h = if cfg!(target_arch = "x86_64") {
        match irq::request_msi(f, edu_handler, ctx) {
            Ok(h) => { say!("msi: edu MSI on vector {:#x}", h.vector().unwrap_or(0)); h }
            Err(e) => { t.check(false, &format!("request_msi: {:?}", e)); return; }
        }
    } else {
        let line = match f.intx_line() { Some(l) => l, None => { t.check(false, "edu INTx line"); return; } };
        f.set_intx_disable(false);
        match irq::request_irq(irq::IrqSource::Line(line), edu_handler, ctx) {
            Ok(h) => { say!("msi: edu INTx on GIC INTID {}", line); h }
            Err(e) => { t.check(false, &format!("request_irq(Line): {:?}", e)); return; }
        }
    };
    // 1. Raise-by-register interrupt.
    unsafe { ((base + 0x60) as *mut u32).write_volatile(0x1234); }
    let got = st.done.wait_timeout(1_000_000_000);
    t.check(got && st.last_status.load(Ordering::Acquire) == 0x1234, "edu interrupt delivered, handler acked status 0x1234");
    t.check(st.in_irq_ok.load(Ordering::Acquire) == 1, "handler ran in hard-IRQ context");
    // 2. DMA RAM -> edu -> RAM with completion interrupts (edu DMA mask: 28 bits).
    // edu masks DMA addresses to 28 bits unless started with a wider
    // `dma_mask` (aarch64 RAM starts at 1 GiB, so it needs one).
    let edu_alloc = || mm::buddy::alloc_below(0, 1 << 28).or_else(|| mm::buddy::alloc(0));
    let (src, dst) = (edu_alloc(), edu_alloc());
    let mut expect = 1;
    if let (Some(src), Some(dst)) = (src, dst) {
        expect = 3;
        if src >= 1 << 28 || dst >= 1 << 28 {
            say!("msi: DMA pages above 256 MiB: needs -device edu,dma_mask=0xffffffffffffffff");
        }
        let sp = mm::phys_to_virt(src) as *mut u8;
        let dp = mm::phys_to_virt(dst) as *mut u8;
        for i in 0..4096 { unsafe { sp.add(i).write((i * 7 + 3) as u8); dp.add(i).write(0); } }
        let dma = |from: u64, to: u64, cmd: u64| unsafe {
            ((base + 0x80) as *mut u64).write_volatile(from);
            ((base + 0x88) as *mut u64).write_volatile(to);
            ((base + 0x90) as *mut u64).write_volatile(4096);
            ((base + 0x98) as *mut u64).write_volatile(cmd);
        };
        let a = now();
        dma(src as u64, 0x40000, 1 | 4);
        let r1 = st.done.wait_timeout(1_000_000_000);
        dma(0x40000, dst as u64, 1 | 2 | 4);
        let r2 = st.done.wait_timeout(1_000_000_000);
        let same = (0..4096).all(|i| unsafe { dp.add(i).read() == ((i * 7 + 3) as u8) });
        t.check(r1 && r2 && same, &format!("edu DMA round trip with completion IRQs ({} us)", (now() - a) / 1000));
        mm::buddy::free(src, 0);
        mm::buddy::free(dst, 0);
    }
    t.check(st.irqs.load(Ordering::Acquire) == expect, &format!("exactly {} interrupts ({})", expect, st.irqs.load(Ordering::Acquire)));
    irq::free_irq(h);
    if cfg!(target_arch = "aarch64") { f.set_intx_disable(true); }
    unsafe { ((base + 0x60) as *mut u32).write_volatile(0x1); }
    kthread::msleep(20);
    t.check(st.irqs.load(Ordering::Acquire) == expect, "no delivery after free_irq");
    unsafe { ((base + 0x64) as *mut u32).write_volatile(0xFFFF_FFFF); }
    mm::kva::iounmap(base);
}

/// MSI-X test on a spare modern virtio-rng function (not the one the kernel's
/// rng driver claimed): one request on queue 0, its completion on MSI-X entry
/// 0; then the same with the entry masked (no delivery, PBA pending) and
/// unmasked (delivery).
#[cfg(target_arch = "x86_64")]
fn virtio_rng_msix_test(t: &mut T, f: drivers::pci::PciFunction) {
    use drivers::irq::{self, MsixTable};
    f.enable_mem_and_bus_master();
    // Find common / notify cfg via the vendor capabilities.
    let (mut common, mut notify, mut mult) = (0usize, 0usize, 0u32);
    for (id, off) in f.capabilities() {
        if id != drivers::pci::cap::VENDOR { continue; }
        let ty = f.read8(off + 3);
        let bar = f.read8(off + 4) as usize;
        let o = f.read32(off + 8) as u64;
        let len = f.read32(off + 12) as usize;
        let b = match f.bar(bar) { Some(b) if !b.io && b.base != 0 => b, _ => continue };
        let va = mm::kva::ioremap(b.base + o, len.max(4), mm::kva::CacheMode::Uncached).unwrap_or(0);
        match ty { 1 => common = va, 2 => { notify = va; mult = f.read32(off + 16); } _ => { if va != 0 { mm::kva::iounmap(va); } } }
    }
    if common == 0 || notify == 0 { t.check(false, "virtio-rng common/notify cfg"); return; }
    let w8 = |o: usize, v: u8| unsafe { ((common + o) as *mut u8).write_volatile(v) };
    let r8 = |o: usize| unsafe { ((common + o) as *const u8).read_volatile() };
    let w16 = |o: usize, v: u16| unsafe { ((common + o) as *mut u16).write_volatile(v) };
    let r16 = |o: usize| unsafe { ((common + o) as *const u16).read_volatile() };
    let w32 = |o: usize, v: u32| unsafe { ((common + o) as *mut u32).write_volatile(v) };
    let w64 = |o: usize, v: u64| unsafe { ((common + o) as *mut u64).write_volatile(v) };
    w8(0x14, 0);
    let a = now();
    while r8(0x14) != 0 && now() - a < 100_000_000 { core::hint::spin_loop(); }
    w8(0x14, 1 | 2);
    w32(0x08, 1); w32(0x0C, 1); // VERSION_1
    w32(0x08, 0); w32(0x0C, 0);
    w8(0x14, 1 | 2 | 8);
    if r8(0x14) & 8 == 0 { t.check(false, "virtio-rng FEATURES_OK"); return; }
    let tbl = match MsixTable::enable(f) { Ok(x) => x, Err(e) => { t.check(false, &format!("MsixTable::enable {:?}", e)); return; } };
    static RNG_IRQS: AtomicU32 = AtomicU32::new(0);
    static RNG_DONE: KCompletion = KCompletion::new();
    extern "C" fn rng_handler(_c: usize) -> irq::IrqReturn {
        RNG_IRQS.fetch_add(1, Ordering::AcqRel);
        RNG_DONE.complete();
        irq::IrqReturn::Handled
    }
    let h = match tbl.request(0, rng_handler, 0) { Ok(h) => h, Err(e) => { t.check(false, &format!("msix request {:?}", e)); tbl.disable(); return; } };
    say!("msi: virtio-rng MSI-X entry 0 of {} on vector {:#x}", tbl.entries(), h.vector().unwrap_or(0));
    w16(0x10, 0xFFFF);
    w16(0x16, 0);
    let qsz = r16(0x18).min(8).max(1);
    w16(0x18, qsz);
    w16(0x1A, 0);
    t.check(r16(0x1A) == 0, "device accepted MSI-X vector 0 for queue 0");
    let ring = mm::buddy::alloc(0).unwrap();
    let buf = mm::buddy::alloc(0).unwrap();
    let rv = mm::phys_to_virt(ring);
    unsafe { core::ptr::write_bytes(rv as *mut u8, 0, 4096); }
    let (desc, avail, used) = (ring, ring + 0x400, ring + 0x800);
    w64(0x20, desc as u64); w64(0x28, avail as u64); w64(0x30, used as u64);
    let qnoff = r16(0x1E) as usize;
    w16(0x1C, 1);
    w8(0x14, 1 | 2 | 8 | 4);
    let post = |n: u16| unsafe {
        let d = (rv as *mut u64, (rv + 8) as *mut u32, (rv + 12) as *mut u16);
        d.0.write_volatile(buf as u64 + n as u64 * 64);
        d.1.write_volatile(64);
        d.2.write_volatile(2); // VIRTQ_DESC_F_WRITE
        let av = rv + 0x400;
        ((av + 4 + 2 * (n as usize % qsz as usize)) as *mut u16).write_volatile(0);
        core::sync::atomic::fence(Ordering::SeqCst);
        ((av + 2) as *mut u16).write_volatile(n + 1);
        core::sync::atomic::fence(Ordering::SeqCst);
        ((notify + qnoff * mult as usize) as *mut u16).write_volatile(0);
    };
    let used_idx = || unsafe { ((rv + 0x800 + 2) as *const u16).read_volatile() };
    post(0);
    let ok1 = RNG_DONE.wait_timeout(1_000_000_000);
    t.check(ok1 && used_idx() == 1 && RNG_IRQS.load(Ordering::Acquire) == 1, "MSI-X: queue completion interrupt delivered");
    tbl.set_masked(0, true);
    post(1);
    kthread::msleep(100);
    let pend = tbl.pending(0);
    t.check(used_idx() == 2 && RNG_IRQS.load(Ordering::Acquire) == 1 && pend, &format!("MSI-X: masked entry holds the interrupt (pending bit {})", pend));
    tbl.set_masked(0, false);
    let ok3 = RNG_DONE.wait_timeout(1_000_000_000);
    t.check(ok3 && RNG_IRQS.load(Ordering::Acquire) == 2, "MSI-X: unmask delivers the pending interrupt");
    w8(0x14, 0);
    irq::free_irq(h);
    tbl.disable();
    mm::buddy::free(ring, 0);
    mm::buddy::free(buf, 0);
    mm::kva::iounmap(common);
    mm::kva::iounmap(notify);
}

fn t_msi() -> T {
    let mut t = T::new("msi");
    let devs = drivers::pci::scan();
    match devs.iter().find(|d| d.vendor_id == 0x1234 && d.device_id == 0x11e8) {
        Some(d) => edu_test(&mut t, d.function()),
        None => t.skip("no edu device (QEMU: -device edu)"),
    }
    // Vector allocator basics (x86_64).
    #[cfg(target_arch = "x86_64")]
    {
        let a = drivers::irq::alloc_vector();
        let b = drivers::irq::alloc_vector();
        t.check(a.is_some() && b.is_some() && a != b && a.unwrap() >= drivers::irq::ALLOC_FIRST, &format!("alloc_vector hands out distinct vectors ({:?}, {:?})", a, b));
        if let (Some(a), Some(b)) = (a, b) {
            drivers::irq::free_vector(a);
            let c = drivers::irq::alloc_vector();
            t.check(c == Some(a), "freed vector is reused");
            drivers::irq::free_vector(b);
            if let Some(c) = c { drivers::irq::free_vector(c); }
        }
        let gpu = drivers::vgpu::ctrlq_msix_vector();
        say!("msi: virtio-gpu control queue vector {:#x}, {} interrupts so far", gpu, if gpu != 0 { drivers::irq::vector_count(gpu) } else { 0 });
        let rngs: Vec<_> = devs.iter().filter(|d| d.vendor_id == 0x1af4 && d.device_id == 0x1044).collect();
        if rngs.len() >= 2 {
            virtio_rng_msix_test(&mut t, rngs[rngs.len() - 1].function());
        } else {
            say!("msi: no spare virtio-rng for the MSI-X test (add -device virtio-rng-pci,disable-legacy=on)");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let r = drivers::irq::request_msi(drivers::pci::PciFunction::new(0, 0, 0), edu_handler, 0);
        t.check(matches!(r, Err(drivers::irq::IrqError::Unsupported) | Err(drivers::irq::IrqError::NotFound)), "aarch64: MSI reports Unsupported (no ITS yet)");
    }
    t
}

// ── firmware ────────────────────────────────────────────────────────────────

/// POSIX `cksum` (CRC-32/CKSUM over the data then the length), comparable
/// with the guest's `cksum` tool.
struct Cksum { crc: u32, len: u64, tab: [u32; 256] }
impl Cksum {
    fn new() -> Cksum {
        let mut tab = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i << 24;
            for _ in 0..8 { c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 }; }
            tab[i as usize] = c;
        }
        Cksum { crc: 0, len: 0, tab }
    }
    #[inline]
    fn byte(&mut self, b: u8) { self.crc = (self.crc << 8) ^ self.tab[((self.crc >> 24) as u8 ^ b) as usize]; }
    fn update(&mut self, d: &[u8]) {
        for (i, &b) in d.iter().enumerate() {
            self.byte(b);
            if i & 0xFFFF == 0xFFFF { kthread::cond_resched(); }
        }
        self.len += d.len() as u64;
    }
    fn finish(mut self) -> u32 {
        let mut n = self.len;
        while n != 0 { self.byte(n as u8); n >>= 8; }
        !self.crc
    }
}

// ── gpulock ─────────────────────────────────────────────────────────────────

/// A framebuffer-console print made while this CPU holds `VIRTIO_GPU`
/// (bug L5.2): the print drains the console outbox, whose framebuffer flush
/// needs `VIRTIO_GPU`. Before the fix this spun forever (`[WDOG] ... spinning
/// for VIRTIO_GPU held by` this CPU) and the test never finished; now the
/// flush is put back and sent once the lock is free.
/// All of it a second time as code of another loadable module (a generation no module has), as when a module prints
/// while it loads: with the driver as a module its lock note was refused as that module's, and the print spun again.
#[cfg(any(feature = "drv-virtio-gpu", feature = "mod-virtio-gpu"))]
fn t_gpulock() -> T {
    let mut t = T::new("gpulock");
    // Where the console does not need the card during the boot, the first program that opens it starts the driver, which can
    // be after this thread.
    let t0 = now();
    while !drivers::vgpu::present() && now() - t0 < 30_000_000_000 { kthread::msleep(20); }
    if !drivers::vgpu::present() { t.skip("no virtio-gpu device"); return t; }
    gpulock_print(&mut t, "from the kernel");
    let prev = sched::kmodgen::get();
    sched::kmodgen::set(u16::MAX);
    gpulock_print(&mut t, "from another module");
    let after = sched::kmodgen::get();
    sched::kmodgen::set(prev);
    t.check(after == u16::MAX, "the driver calls gave the caller's module generation back");
    t
}

#[cfg(any(feature = "drv-virtio-gpu", feature = "mod-virtio-gpu"))]
fn gpulock_print(t: &mut T, who: &str) {
    let before = drivers::framebuffer::FLUSH_DEFERRED_REENTRY.load(Ordering::Relaxed);
    let t0 = now();
    {
        let _g = drivers::vgpu::lock_held();
        t.check(drivers::framebuffer::gpu_held_here(), &format!("VIRTIO_GPU held by this CPU, {}", who));
        // Through the framebuffer console, not `log` (raw UART).
        crate::serial_print_str("[KTEST] gpulock: console line printed under VIRTIO_GPU\n");
    }
    let dt = now() - t0;
    t.check(true, &format!("console print under VIRTIO_GPU returned, {}", who));
    say!("gpulock: print under the lock took {} us, re-entrant flushes put back {}",
         dt / 1000, drivers::framebuffer::FLUSH_DEFERRED_REENTRY.load(Ordering::Relaxed) - before);
    t.check(!drivers::framebuffer::gpu_held_here(), "VIRTIO_GPU released");
    drivers::framebuffer::fb_flush_deferred();
}

fn t_firmware(path: Option<&str>) -> T {
    let mut t = T::new("firmware");
    let a = now();
    while !drivers::firmware::root_ready() && now() - a < 120_000_000_000 { kthread::msleep(100); }
    if !drivers::firmware::root_ready() { t.check(false, "real root mounted within 120 s"); return t; }
    say!("firmware: root ready after {} ms", (now() - a) / 1_000_000);
    t.check(matches!(drivers::firmware::firmware_size("/no/such/firmware.bin"), Err(drivers::firmware::FwError::Fs(-2))), "missing file -> ENOENT");
    let candidates = ["/bin/mame", "/usr/lib/firefox/libxul.so", "/usr/lib/libxul.so", "/bin/brush", "/bin/init"];
    let p: String = match path {
        Some(p) => String::from(p),
        None => {
            let mut best = (0u64, "");
            for c in candidates { if let Ok(s) = drivers::firmware::firmware_size(c) { if s > best.0 { best = (s, c); } } }
            String::from(best.1)
        }
    };
    let size = match drivers::firmware::firmware_size(&p) { Ok(s) => s, Err(e) => { t.check(false, &format!("size of {}: {:?}", p, e)); return t; } };
    say!("firmware: {} is {} bytes", p, size);
    let a = now();
    let mut ck = Cksum::new();
    let streamed = drivers::firmware::read_firmware_chunked(&p, &mut |_, d| ck.update(d));
    let c_stream = ck.finish();
    let dt_s = now() - a;
    t.check(streamed == Ok(size), "chunked read delivered every byte");
    let a = now();
    let fw = drivers::firmware::request_firmware(&p, usize::MAX);
    let dt_l = now() - a;
    match fw {
        Ok(mut fw) => {
            let mut ck = Cksum::new();
            for c in fw.chunks() { ck.update(c); }
            let c_pages = ck.finish();
            t.check(fw.len() as u64 == size && fw.pages().len() == (fw.len() + 4095) / 4096, &format!("page list: {} pages", fw.pages().len()));
            t.check(c_pages == c_stream, "page-list checksum == streamed checksum");
            match fw.map() {
                Some(v) => {
                    let mut ck = Cksum::new();
                    ck.update(unsafe { core::slice::from_raw_parts(v as *const u8, fw.len()) });
                    t.check(ck.finish() == c_stream, "contiguous vmap view checksum matches");
                }
                None => t.check(false, "Firmware::map"),
            }
            let mut b = [0u8; 16];
            let n = fw.read_at(fw.len().saturating_sub(10), &mut b);
            t.check(n == 10.min(fw.len()), "read_at clamps at EOF");
            say!("firmware: {} cksum {} {} (stream {} ms, load {} ms) -- compare with guest `cksum {}`",
                p, c_stream, size, dt_s / 1_000_000, dt_l / 1_000_000, p);
        }
        Err(e) => t.check(false, &format!("request_firmware: {:?}", e)),
    }
    let (free0, _) = (mm::buddy::free_pages(), 0);
    say!("firmware: buddy free pages after release {}", free0);
    t
}

static SPINFW_LOCK: spin::Mutex<()> = spin::Mutex::new(());

/// `ktest=spinfw[,..] ktest.fw=/etc/<file>` (lane f2fsatomic): start a thread that, once a
/// second, takes a spin lock and reads `ktest.fw` (default /etc/brcmf.ctl, normally absent)
/// through `request_firmware` under it - the wifi-brcmf pattern (a driver polling its ctl
/// file inside a spin-locked radio op). Every such open reaches the f2fs server from a context
/// that may not sleep; before the fix each one counted as a writer and, with the cache
/// full, ran a locked checkpoint. Never returns a result; the thread runs until reboot.
fn t_spinfw(path: Option<&str>) -> T {
    let mut t = T::new("spinfw");
    let p = String::from(path.unwrap_or("/etc/brcmf.ctl"));
    let a = now();
    while !drivers::firmware::root_ready() && now() - a < 120_000_000_000 { kthread::msleep(100); }
    if !drivers::firmware::root_ready() { t.check(false, "real root mounted within 120 s"); return t; }
    let ok = kthread::spawn("ktest-spinfw", move || {
        let mut n = 0u32;
        loop {
            {
                let _g = SPINFW_LOCK.lock();
                let _ = drivers::firmware::request_firmware(&p, 64 * 1024);
            }
            n += 1;
            if n % 30 == 0 { say!("spinfw: {} polls", n); }
            kthread::msleep(1000);
        }
    }).is_some();
    t.check(ok, "spinfw thread started");
    t
}

/// `ktest=memperf`: throughput of the kernel memcpy/memset/memmove on RAM
/// (HHDM, write-back), aligned and misaligned, plus a content check.
fn t_memperf() -> T {
    use core::hint::black_box;
    let mut t = T::new("memperf");
    const ORDER: usize = 8; // 1 MiB
    const SZ: usize = 4096 << ORDER;
    let (pa, pb) = match (mm::buddy::alloc(ORDER), mm::buddy::alloc(ORDER)) {
        (Some(a), Some(b)) => (a, b),
        _ => { t.skip("no 1 MiB block"); return t; }
    };
    let a = mm::phys_to_virt(pa) as *mut u8;
    let b = mm::phys_to_virt(pb) as *mut u8;
    for i in 0..SZ { unsafe { a.add(i).write_volatile((i * 7 + 3) as u8); } }
    let bench = |what: &str, reps: usize, bytes: usize, f: &mut dyn FnMut()| {
        kthread::cond_resched();   // not inside a measurement
        f();
        let t0 = now();
        for _ in 0..reps { f(); }
        let ns = (now() - t0).max(1);
        say!("memperf {:<22} {:>6} MB/s", what, (reps * bytes) as u64 * 1000 / ns);
    };
    unsafe {
        bench("memcpy 4K aligned", 4096, 4096, &mut || {
            core::ptr::copy_nonoverlapping(black_box(a as *const u8), black_box(b), black_box(4096));
        });
        bench("memcpy 1M aligned", 32, SZ, &mut || {
            core::ptr::copy_nonoverlapping(black_box(a as *const u8), black_box(b), black_box(SZ));
        });
        bench("memcpy 1M src+3", 32, SZ - 8, &mut || {
            core::ptr::copy_nonoverlapping(black_box(a.add(3) as *const u8), black_box(b), black_box(SZ - 8));
        });
        bench("memset 1M", 32, SZ, &mut || {
            core::ptr::write_bytes(black_box(b), black_box(0x5a), black_box(SZ));
        });
        bench("memmove 1M up+8", 32, SZ - 8, &mut || {
            core::ptr::copy(black_box(a as *const u8), black_box(a.add(8)), black_box(SZ - 8));
        });
        bench("memmove 1M down+5", 32, SZ - 8, &mut || {
            core::ptr::copy(black_box(a.add(5) as *const u8), black_box(a), black_box(SZ - 8));
        });
        kthread::cond_resched();
        // Content check: misaligned copy, then compare byte by byte.
        for i in 0..SZ { a.add(i).write_volatile((i * 13 + 1) as u8); }
        core::ptr::copy_nonoverlapping(black_box(a.add(5) as *const u8), black_box(b.add(2)), black_box(SZ - 16));
        let mut bad = 0usize;
        for i in 0..SZ - 16 {
            if b.add(2 + i).read_volatile() != a.add(5 + i).read_volatile() { bad += 1; }
        }
        t.check(bad == 0, "misaligned 1 MiB memcpy content");
    }
    mm::buddy::free(pa, ORDER);
    mm::buddy::free(pb, ORDER);
    t
}

// ---- K2a: KMS class + KDrmOps tail ----
mod k2a {
    use drivers::drm_class::{KDrmOps, KDrmPrime, KDRM_NOT_MINE};
    use drivers::kms_class::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    pub static HITS: AtomicU32 = AtomicU32::new(0);
    pub static NAME: &[u8] = b"ktest-kms";
    pub static MODS: [u64; 2] = [0, 0x1234];
    extern "C" fn mode(_c: usize, o: *mut u32) { unsafe { *o = 640; *o.add(1) = 480; *o.add(2) = 60; } }
    extern "C" fn fb_create(c: usize, r: *const KKmsFbReq, _o: u32) -> i64 {
        let r = unsafe { &*r };
        if c != 0xC0DE { return -5; }
        if r.handle == 99 { return KMS_NOT_MINE; }
        if r.handle == 98 { return -22; }
        if r.has_modifier && r.modifier == 0x1234 { 77 } else { 0x40 + r.pitch as i64 }
    }
    extern "C" fn fb_destroy(_c: usize, t: u32) { HITS.fetch_add(t, Ordering::SeqCst); }
    extern "C" fn present(_c: usize, t: u32, _x: u32, _y: u32, has: bool, r: *const [i32; 4], n: usize) -> i32 {
        if has && n == 2 && unsafe { (*r.add(1))[2] } == 40 { return 0; }
        if !has && n == 0 && t == 5 { 0 } else { -22 }
    }
    extern "C" fn restore(_c: usize) { HITS.fetch_add(1000, Ordering::SeqCst); }
    pub static BE: KKmsBackendOps = KKmsBackendOps {
        size: core::mem::size_of::<KKmsBackendOps>() as u32, name: NAME.as_ptr(), name_len: 9, mode,
        modifiers: MODS.as_ptr(), n_modifiers: 2, fb_create, fb_destroy, present, console_restore: Some(restore),
    };
    extern "C" fn queue(_c: usize, t: u32, _x: u32, _y: u32, ev: u32) -> i32 { if t == 1 && ev == 9 { 0 } else { -16 } }
    extern "C" fn event(_c: usize, ev: u32) { HITS.fetch_add(ev, Ordering::SeqCst); }
    extern "C" fn busy(_c: usize) -> bool { true }
    extern "C" fn wait(_c: usize, ns: u64) -> bool { ns == 7 }
    pub static FL: KKmsFlipOps = KKmsFlipOps { size: core::mem::size_of::<KKmsFlipOps>() as u32, queue, event, busy, wait_idle: wait, queue_async: None, frame: None, wait_frame: None, vblank_enable: None, queue_fenced: None, flip_check: None };
    extern "C" fn cset(_c: usize, s: *const KKmsCursorSrc, x: i32, y: i32) -> bool { let s = unsafe { &*s }; s.token == 3 && s.width == 64 && x == -4 && y == 5 }
    extern "C" fn cmove(_c: usize, x: i32, _y: i32) { HITS.fetch_add(x as u32, Ordering::SeqCst); }
    extern "C" fn chide(_c: usize) { HITS.fetch_add(100_000, Ordering::SeqCst); }
    pub static CU: KKmsCursorOps = KKmsCursorOps { size: core::mem::size_of::<KKmsCursorOps>() as u32, cursor_size: 64, set: cset, move_to: cmove, hide: chide };
    extern "C" fn ocount(_c: usize) -> usize { 2 }
    fn fill(i: usize, o: *mut KKmsConnInfo) -> bool {
        if i > 1 { return false; }
        let o = unsafe { &mut *o };
        o.conn_type = 11; o.type_id = i as u32 + 1; o.connected = i == 0; o.nmodes = 1;
        o.modes[0] = KKmsTiming { clock_khz: 148500, h: [1920, 2008, 2052, 2200], v: [1080, 1084, 1089, 1125], flags: 5 };
        if i == 0 { o.edid[0][1] = 0xff; o.edid[7][15] = 0x5a; o.edid_len = 128; }
        true
    }
    extern "C" fn oinfo(_c: usize, i: usize, o: *mut KKmsConnInfo) -> bool { fill(i, o) }
    extern "C" fn ocached(_c: usize, i: usize, o: *mut KKmsConnInfo) -> bool { fill(i, o) && i == 0 }
    extern "C" fn omask(_c: usize, i: usize) -> u32 { 1 << i }
    pub static OU: KKmsOutputsOps = KKmsOutputsOps { size: core::mem::size_of::<KKmsOutputsOps>() as u32, count: ocount, info: oinfo, cached: ocached, crtc_mask: omask, ext_edid: None };
    extern "C" fn pmodeset(_c: usize, i: usize, t: *const KKmsTiming) -> i32 { if i == 1 && unsafe { (*t).clock_khz } == 148500 { 0 } else { -22 } }
    extern "C" fn pdisable(_c: usize) { HITS.fetch_add(1_000_000, Ordering::SeqCst); }
    extern "C" fn pmode(_c: usize, o: *mut u32) -> bool { unsafe { *o = 1920; *o.add(1) = 1080; *o.add(2) = 60; } true }
    pub static P2: KKmsPipe2Ops = KKmsPipe2Ops {
        size: core::mem::size_of::<KKmsPipe2Ops>() as u32, name: NAME.as_ptr(), name_len: 9, modeset: pmodeset, disable: pdisable,
        queue, event, busy, wait_idle: wait, mode: pmode, dumb_ok: true, has_cursor: true,
        queue_fenced: None, frame: None, wait_frame: None, vblank_enable: None, console_restore: None, flip_check: None,
    };

    // KDrmOps with the tail
    extern "C" fn ioctl(_c: usize, _cmd: u32, _a: usize, _o: u32) -> i64 { KDRM_NOT_MINE }
    extern "C" fn gclose(_c: usize, _h: u32, _o: u32) -> i64 { KDRM_NOT_MINE }
    extern "C" fn dmmap(_c: usize, _t: u64, _o: u32, _u: *mut bool) -> u64 { 0 }
    extern "C" fn drel(_c: usize, _o: u32) {}
    extern "C" fn pexp(_c: usize, _h: u32, _o: u32, _out: *mut KDrmPrime) -> bool { false }
    extern "C" fn pimp(_c: usize, _o: u32, _op: u32) -> u32 { 0 }
    extern "C" fn bor(_c: usize, _o: u32) -> bool { false }
    extern "C" fn fdone(_c: usize, _f: u64) -> bool { false }
    extern "C" fn sattr(_c: usize, _a: *const u8, _l: usize, _o: *mut u8, _cap: usize) -> i64 { -1 }
    extern "C" fn mpin(_c: usize, tok: usize, len: usize, _o: u32, out: *mut usize, cap: usize) -> i64 {
        if tok == 0x7000 { return KDRM_NOT_MINE; }
        if tok == 0x8000 { return 0; }
        let n = (len / 4096).min(cap);
        for i in 0..n { unsafe { *out.add(i) = tok + i * 4096; } }
        n as i64
    }
    extern "C" fn ptext(_c: usize, out: *mut u8, cap: usize) -> i64 {
        let s = b"i915: ktest\n";
        if cap >= s.len() { unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()); } }
        s.len() as i64
    }
    extern "C" fn pdedup(_c: usize, o: u32) -> bool { o == 7 }
    extern "C" fn ptm(_c: usize, o: u32, off: u64, f: *const usize, n: usize) { if o == 3 && off == 0x1000 && n == 2 && unsafe { *f.add(1) } == 0xB000 { HITS.fetch_add(1 << 20, Ordering::SeqCst); } }
    extern "C" fn ptf(_c: usize, fd: i32, op: u32, o: u32, h: u32) { if fd == 5 && op == 6 && o == u32::MAX && h == 8 { HITS.fetch_add(1 << 24, Ordering::SeqCst); } }
    pub static DRM: KDrmOps = KDrmOps {
        size: core::mem::size_of::<KDrmOps>() as u32, ver_major: 1, ver_minor: 0, ver_patch: 0, user_args: false,
        name: NAME.as_ptr(), name_len: 9, date: NAME.as_ptr(), date_len: 0, desc: NAME.as_ptr(), desc_len: 0,
        ioctl, gem_close: gclose, mmap: dmmap, release_open: drel, prime_export: pexp, prime_import: pimp, bo_release: bor,
        fence_done: fdone, sysfs_attr: sattr,
        mmap_pin: Some(mpin), proc_text: Some(ptext), prime_dedup: Some(pdedup), ptecheck_mmap: Some(ptm), ptecheck_fd_to_handle: Some(ptf),
    };
}

/// The kmod KMS tables are an ABI (lib/kmod-gpu mirrors them): a field added or moved changes a
/// size or an appended-field offset here, so it cannot slip by unnoticed. Update the numbers
/// together with lib/kmod-gpu (and keep the size-gated reads in kms_class.rs).
fn kmodkapi_kms_abi(t: &mut T) {
    use drivers::kms_class::*;
    use core::mem::{offset_of, size_of};
    t.check(size_of::<KKmsTiming>() == 24 && size_of::<KKmsConnInfo>() == 264, "kms abi: KKmsTiming = 24, KKmsConnInfo = 264");
    t.check(size_of::<KKmsBackendOps>() == 80, "kms abi: KKmsBackendOps = 80");
    t.check(size_of::<KKmsFlipOps>() == 88 && offset_of!(KKmsFlipOps, queue_async) == 40
        && offset_of!(KKmsFlipOps, vblank_enable) == 64 && offset_of!(KKmsFlipOps, queue_fenced) == 72 && offset_of!(KKmsFlipOps, flip_check) == 80, "kms abi: KKmsFlipOps = 88, appended fields at 40/64/72/80");
    t.check(size_of::<KKmsCursorOps>() == 32, "kms abi: KKmsCursorOps = 32");
    t.check(size_of::<KKmsOutputsOps>() == 48 && offset_of!(KKmsOutputsOps, ext_edid) == 40, "kms abi: KKmsOutputsOps = 48, ext_edid at 40");
    t.check(size_of::<KKmsPipe2Ops>() == 136 && offset_of!(KKmsPipe2Ops, queue_fenced) == 88
        && offset_of!(KKmsPipe2Ops, console_restore) == 120 && offset_of!(KKmsPipe2Ops, flip_check) == 128, "kms abi: KKmsPipe2Ops = 136, appended fields from 88");
    t.check(size_of::<KKmsPipesOps>() == 24 && size_of::<KKmsOutputsXOps>() == 16 && size_of::<KKmsModesetAOps>() == 24, "kms abi: Pipes/OutputsX/ModesetA = 24/16/24");
    t.check(size_of::<KKmsOverlayOps>() == 40, "kms abi: KKmsOverlayOps = 40");
    // Every table a module hands over carries its own size: the ktest tables do.
    t.check(k2a::BE.size as usize == size_of::<KKmsBackendOps>() && k2a::FL.size as usize == size_of::<KKmsFlipOps>()
        && k2a::P2.size as usize == size_of::<KKmsPipe2Ops>(), "kms abi: tables carry size_of");
}
fn kmodkapi_k2a(t: &mut T) {
    use crate::kmod::{exports, registry};
    use kmod_abi::{KmodId, RegKind};
    use drivers::{gpu_kms, kms_class::*};
    use core::sync::atomic::Ordering;
    let owner = KmodId(60020);
    let reg = |k: u32, p: *const u8| exports::kapi_kms_register(owner, k, p, 0xC0DE);
    for n in ["kapi_kms_register", "kapi_kms_set_internal_panel", "kapi_drm_hotplug", "kapi_drm_link_bad", "kapi_ext_present_stats", "kapi_tmpfs_census"] {
        t.check(exports::lookup(n).is_some(), "k2a export in KSYMTAB");
    }
    t.check(reg(KIND_BACKEND, core::ptr::null()) == -22 && reg(99, &k2a::BE as *const _ as *const u8) == -22, "k2a: null table / bad kind = -22");
    let before = registry::reg_count(owner);
    t.check(reg(KIND_BACKEND, &k2a::BE as *const _ as *const u8) == 0 && gpu_kms::active(), "k2a: backend registered");
    t.check(reg(KIND_BACKEND, &k2a::BE as *const _ as *const u8) == -17, "k2a: second backend = -17");
    t.check(registry::reg_count(owner) == before + 1, "k2a: registration recorded once");
    let mut seen = false;
    registry::registrations(owner, &mut |k, _| if k == RegKind::KMS { seen = true });
    t.check(seen, "k2a: KMS registration kind recorded");
    let b = gpu_kms::backend().unwrap();
    t.check(b.name == "ktest-kms" && (b.mode)() == (640, 480, 60) && b.modifiers == &[0, 0x1234], "k2a: backend name/mode/modifiers");
    let rq = |h: u32, pitch: u32, m: Option<u64>| gpu_kms::KmsFbReq { handle: h, width: 1, height: 1, pitch, offset: 0, fourcc: 0, modifier: m, handle1: 0, pitch1: 0, offset1: 0 };
    t.check(matches!((b.fb_create)(&rq(1, 8, None), 1), Some(Ok(0x48))), "k2a: fb_create token");
    t.check(matches!((b.fb_create)(&rq(1, 8, Some(0x1234)), 1), Some(Ok(77))), "k2a: fb_create modifier flattened");
    t.check((b.fb_create)(&rq(99, 8, None), 1).is_none(), "k2a: fb_create NOT_MINE = None");
    t.check(matches!((b.fb_create)(&rq(98, 8, None), 1), Some(Err(_))), "k2a: fb_create errno");
    t.check((b.present)(5, 0, 0, None).is_ok(), "k2a: present without rects");
    t.check((b.present)(5, 0, 0, Some(&[(0, 0, 10, 10), (1, 1, 40, 40)])).is_ok(), "k2a: present rects flattened");
    k2a::HITS.store(0, Ordering::SeqCst);
    (b.fb_destroy)(3); gpu_kms::console_restore();
    t.check(k2a::HITS.load(Ordering::SeqCst) == 1003, "k2a: fb_destroy + console_restore forwarded");
    t.check(gpu_kms::flip().is_none() && gpu_kms::cursor().is_none() && gpu_kms::pipe2().is_none(), "k2a: halves absent before registration");
    t.check(reg(KIND_FLIP, &k2a::FL as *const _ as *const u8) == 0 && reg(KIND_FLIP, &k2a::FL as *const _ as *const u8) == -17, "k2a: flip once");
    let f = gpu_kms::flip().unwrap();
    t.check((f.queue)(1, 0, 0, 9).is_ok() && (f.queue)(2, 0, 0, 9).is_err() && (f.busy)() && (f.wait_idle)(7) && !(f.wait_idle)(8), "k2a: flip adapters");
    k2a::HITS.store(0, Ordering::SeqCst);
    (f.event)(5);
    t.check(k2a::HITS.load(Ordering::SeqCst) == 5, "k2a: flip event");
    t.check(reg(KIND_CURSOR, &k2a::CU as *const _ as *const u8) == 0, "k2a: cursor registered");
    let c = gpu_kms::cursor().unwrap();
    let src = gpu_kms::KmsCursorSrc { token: 3, phys: 0, pitch: 256, width: 64, height: 64 };
    k2a::HITS.store(0, Ordering::SeqCst);
    (c.move_to)(6, 0); (c.hide)();
    t.check(c.size == 64 && (c.set)(&src, -4, 5) && !(c.set)(&src, 0, 0) && k2a::HITS.load(Ordering::SeqCst) == 100_006, "k2a: cursor adapters");
    t.check(reg(KIND_OUTPUTS, &k2a::OU as *const _ as *const u8) == 0, "k2a: outputs registered");
    let o = gpu_kms::outputs().unwrap();
    let i0 = (o.info)(0).unwrap();
    t.check((o.count)() == 2 && i0.conn_type == 11 && i0.connected && i0.nmodes == 1 && i0.modes[0].clock_khz == 148500 && i0.modes[0].h[3] == 2200 && i0.modes[0].flags == 5, "k2a: outputs info flattened");
    t.check({ let e = i0.edid_vec(); e.len() == 128 && e[1] == 0xff && e[127] == 0x5a } && (o.info)(1).unwrap().edid_vec().is_empty(), "k2a: outputs EDID plumbed through KmsConnInfo");
    t.check((o.cached)(1).is_none() && (o.info)(2).is_none() && (o.crtc_mask)(1) == 2, "k2a: outputs cached/none/mask");
    t.check(reg(KIND_CURSOR2, &k2a::CU as *const _ as *const u8) == 0 && reg(KIND_PIPE2, &k2a::P2 as *const _ as *const u8) == 0, "k2a: pipe2 + its cursor registered");
    let p = gpu_kms::pipe2().unwrap();
    let tm = gpu_kms::KmsTiming { clock_khz: 148500, ..Default::default() };
    t.check((p.modeset)(1, &tm).is_ok() && (p.modeset)(0, &tm).is_err() && (p.mode)() == Some((1920, 1080, 60)) && p.dumb_ok && p.name == "ktest-kms", "k2a: pipe2 adapters");
    t.check(p.cursor.is_some() && (p.cursor.unwrap().set)(&src, -4, 5) && gpu_kms::extra_crtcs() == 1, "k2a: pipe2 cursor + extra crtcs");
    exports::kapi_kms_set_internal_panel(true);
    t.check(gpu_kms::internal_panel(), "k2a: set_internal_panel");
    let mut st = [0u64; 3];
    exports::kapi_ext_present_stats(st.as_mut_ptr());
    t.check(true, "k2a: ext_present_stats callable");

    // KDrmOps tail, resolved through the registration at use time
    t.check(drivers::i915::proc_text().is_none() || cfg!(feature = "drv-i915"), "k2a: proc_text none before a module registers");
    if !drivers::gpu_uapi::active() {
        t.check(exports::kapi_drm_register(owner, &k2a::DRM, 0xC0DE) == 0, "k2a: drm table with tail registered");
        let pin = drivers::drm_device_interface::BACKEND_MMAP_PIN.lock().unwrap();
        t.check(pin(0x7000, 8192, 1).is_none() && pin(0x8000, 8192, 1) == Some(alloc::vec::Vec::new()), "k2a: mmap_pin NOT_MINE / refuse");
        t.check(pin(0x10000, 8192, 1) == Some(alloc::vec![0x10000, 0x11000]), "k2a: mmap_pin frames");
        if !cfg!(feature = "drv-i915") {
            t.check(drivers::i915::proc_text().as_deref() == Some("i915: ktest\n"), "k2a: proc_text via registered table");
            t.check(drivers::i915::prime_dedup(7) && !drivers::i915::prime_dedup(8), "k2a: prime_dedup");
            k2a::HITS.store(0, Ordering::SeqCst);
            drivers::i915::ptecheck_dmabuf_mmap(3, 0x1000, &[0xA000, 0xB000]);
            drivers::i915::ptecheck_fd_to_handle(5, 6, None, 8);
            t.check(k2a::HITS.load(Ordering::SeqCst) == (1 << 20) + (1 << 24), "k2a: ptecheck_* forwarded");
        }
    }
    fn census() -> Option<[u64; 9]> { Some([1, 2, 3, 4, 5, 6, 7, 8, 9]) }
    drivers::drm_class::set_tmpfs_census(census);
    let mut cen = [0u64; 9];
    t.check(exports::kapi_tmpfs_census(cen.as_mut_ptr()) && cen[8] == 9 && !exports::kapi_tmpfs_census(core::ptr::null_mut()), "k2a: tmpfs_census registered late is read at use time");
}

static KT_BL_DUTY: AtomicU32 = AtomicU32::new(0);
extern "C" fn kt_bl_get(ctx: usize, duty: *mut u32, period: *mut u32) -> bool {
    unsafe { *duty = KT_BL_DUTY.load(Ordering::SeqCst); *period = ctx as u32; }
    true
}
extern "C" fn kt_bl_set(_ctx: usize, duty: u32) -> bool { KT_BL_DUTY.store(duty, Ordering::SeqCst); true }

fn kmodkapi_k2b(t: &mut T) {
    use crate::kmod::{exports, registry};
    use kmod_abi::{KBootFb, KmodId, RegKind};
    for n in ["kapi_boot_fb", "kapi_backlight_register", "kapi_page_ref_many", "kapi_page_free_pinned", "kapi_gpu_pages_alloc", "kapi_gpu_pages_charge", "kapi_gpu_pages_zero", "kapi_mem_info", "kapi_irq_save", "kapi_irq_restore"] {
        t.check(exports::lookup(n).is_some(), "k2b export in KSYMTAB");
    }
    // boot framebuffer
    t.check(!exports::kapi_boot_fb(core::ptr::null_mut()), "k2b: boot_fb null out = false");
    let saved = { let mut f = KBootFb::default(); if exports::kapi_boot_fb(&mut f) { Some(f) } else { None } };
    exports::set_boot_fb(0x1234_0000, 640, 480, 2560);
    let mut f = KBootFb::default();
    t.check(exports::kapi_boot_fb(&mut f) && f.phys == 0x1234_0000 && f.width == 640 && f.height == 480 && f.pitch == 2560, "k2b: boot_fb round trip");
    if let Some(o) = saved { exports::set_boot_fb(o.phys, o.width, o.height, o.pitch); }

    // backlight: per-owner records, withdrawn on failed init
    let a = KmodId(60030);
    let b = KmodId(60031);
    t.check(exports::kapi_backlight_register(a, None, None, 0) == -22, "k2b: backlight without callbacks = -22");
    let ctxa = 1000usize;
    t.check(exports::kapi_backlight_register(a, Some(kt_bl_get), Some(kt_bl_set), ctxa) == 0, "k2b: backlight register ok");
    t.check(exports::kapi_backlight_register(b, Some(kt_bl_get), Some(kt_bl_set), 2000) == 0, "k2b: second owner registers");
    let mut seen = false;
    registry::registrations(a, &mut |k, _| if k == RegKind::BACKLIGHT { seen = true });
    t.check(seen, "k2b: backlight registration recorded for owner");
    t.check(drivers::power_sysfs::bl_get().map_or(false, |(d, p)| d == 0 && (p == 1000 || p == 2000)), "k2b: bl_get answered by a module provider");
    t.check(drivers::power_sysfs::bl_set(321) && KT_BL_DUTY.load(Ordering::SeqCst) == 321, "k2b: bl_set reaches the provider");
    t.check(drivers::power_sysfs::bl_count(a.0 as u32) == 1 && drivers::power_sysfs::bl_count(b.0 as u32) == 1, "k2b: one record per owner");
    t.check(registry::release_all(a) && drivers::power_sysfs::bl_count(a.0 as u32) == 0 && drivers::power_sysfs::bl_count(b.0 as u32) == 1, "k2b: failed init withdraws only its owner's provider");
    registry::release_all(b);
    t.check(drivers::power_sysfs::bl_count(b.0 as u32) == 0, "k2b: second owner withdrawn");

    // page references. Whether a page came back is asked of that very page: the count of free pages is
    // moved by every CPU, and init and the servers still start while this runs. A freed page can still be
    // handed out again before we look, or wait for an unfinished kernel unmap (kva::free_frames), so a
    // round that does not see it free is repeated; a page that is never given back fails every round.
    let (mut half, mut whole, mut single) = (false, false, false);
    for round in 0..50 {
        if round != 0 { kthread::udelay(10_000); }
        let p = exports::kapi_page_alloc(1, 0);
        if p == 0 { t.check(false, "k2b: page_alloc order 1"); break; }
        let p0 = p as usize;
        let frames = [p0];
        exports::kapi_page_ref_many(frames.as_ptr(), 1);
        exports::kapi_page_ref_many(core::ptr::null(), 4);
        let refs = (mm::pageref::get(p0), mm::pageref::get(p0 + 4096));
        let held = exports::kapi_page_free_pinned(p, 1);
        let left = mm::pageref::get(p0);
        half |= mm::buddy::frame_is_free(p0 + 4096);
        let kept = !mm::buddy::frame_is_free(p0);
        exports::kapi_page_free(p, 0);
        whole |= mm::buddy::frame_is_free(p0);
        let q = exports::kapi_page_alloc(0, 0);
        let q_held = q != 0 && exports::kapi_page_free_pinned(q, 0);
        single |= q == 0 || mm::buddy::frame_is_free(q as usize);
        // These do not depend on other CPUs: every round must get them right.
        let sure = refs == (2, 1) && held && left == 1 && kept && !q_held;
        if !sure || (half && whole && single) || round == 49 {
            t.check(refs == (2, 1), "k2b: ref_many counts the listed frame only");
            t.check(held, "k2b: free_pinned reports a still-held page");
            t.check(left == 1 && kept, &format!("k2b: free_pinned dropped our ref and kept the held page (ref {}, kept {})", left, kept));
            t.check(half, &format!("k2b: free_pinned freed the unheld page ({} rounds)", round + 1));
            t.check(whole, &format!("k2b: last holder frees the held page ({} rounds, {} unmaps unfinished)", round + 1, mm::kva::parked()));
            t.check(!q_held && single, &format!("k2b: free_pinned on an unshared block frees it whole ({} rounds, {} unmaps unfinished)", round + 1, mm::kva::parked()));
            break;
        }
    }

    // memory totals
    let mut mi = [0u64; 3];
    exports::kapi_mem_info(mi.as_mut_ptr());
    t.check(mi[0] > 0 && mi[1] <= mi[0] && mi[2] == 4096, "k2b: mem_info totals sane");
    exports::kapi_mem_info(core::ptr::null_mut());

    // irq save/restore nests
    let was = exports::kapi_irqs_masked();
    let f1 = exports::kapi_irq_save();
    let m1 = exports::kapi_irqs_masked();
    let f2 = exports::kapi_irq_save();
    exports::kapi_irq_restore(f2);
    let m2 = exports::kapi_irqs_masked();
    exports::kapi_irq_restore(f1);
    t.check(m1 && m2 && exports::kapi_irqs_masked() == was, "k2b: irq_save masks, nested restore keeps mask, outer restore returns to the prior state");
}

// ── lane nvkapi: the GPU-module export group (kernel/src/kmod/exports/nvrm.rs) ──
static KT_NV_WORK: AtomicUsize = AtomicUsize::new(0);
extern "C" fn kt_nv_work(ctx: usize) { KT_NV_WORK.fetch_add(ctx, Ordering::SeqCst); }
extern "C" fn kt_nv_late() {}
extern "C" fn kt_nv_kexec(_b: *mut u8, _c: usize, _bdf: *mut u32) -> i32 { -1 }

fn kmodkapi_nv(t: &mut T) {
    use crate::kmod::{exports, gate, registry};
    use kmod_abi::KmodId;
    for n in ["kapi_wq_create", "kapi_wq_queue", "kapi_wq_flush", "kapi_wq_destroy", "kapi_wq_queue_system", "kapi_wq_flush_system",
              "kapi_sleep_ns", "kapi_cond_resched", "kapi_active_cpu_count", "kapi_realtime_ns", "kapi_current_tgid", "kapi_current_euid",
              "kapi_host_capable", "kapi_exe_path", "kapi_must_finish_begin", "kapi_must_finish_end", "kapi_in_irq", "kapi_atomic_depth", "kapi_sleep_forbidden_reason", "kapi_phys_end",
              "kapi_max_order", "kapi_kva_in_window", "kapi_kva_stats", "kapi_atomic_alloc", "kapi_atomic_free", "kapi_fb_hw_hold", "kapi_nv_bringup",
              "kapi_fb_hw_held", "kapi_fb_scanout_claim", "kapi_fb_scanout_release", "kapi_nvrm_state_set", "kapi_nvrm_state_finish_probing", "kapi_page_reclaim_below",
              "kapi_fatal_signal_pending", "kapi_late_start_register", "kapi_gpu_kexec_register", "kapi_rsdp_phys", "kapi_klog_flush", "kapi_alloc_bo_obj",
              "kapi_fence_wait_stats_take", "kapi_ext_frame_stats_take", "kapi_sync_file_pending", "kapi_tsc_khz", "kapi_msi_set_masked", "kapi_cpu_id"] {
        t.check(exports::lookup(n).is_some(), "nv export in KSYMTAB");
    }
    let a = KmodId(60040);
    let b = KmodId(60041);
    let _g = (gate::create(a), gate::create(b));

    // work queues: owner checks, round trip, failed-init release
    t.check(exports::kapi_wq_create(KmodId(60049), b"x".as_ptr(), 1) == 0, "nv: wq_create without a live module = 0");
    let q = exports::kapi_wq_create(a, b"ktnv".as_ptr(), 4);
    t.check(q != 0 && registry::registrations_of_kind(a, kmod_abi::RegKind::WORKQ) == 1, "nv: wq_create records a WORKQ registration");
    t.check(exports::kapi_wq_queue(b, q, Some(kt_nv_work), 1) == -1, "nv: wq_queue by a non-owner refused (-1)");
    t.check(exports::kapi_wq_flush(b, q) == -1 && exports::kapi_wq_destroy(b, q) == -1, "nv: wq_flush/destroy by a non-owner refused (-1)");
    t.check(exports::kapi_wq_queue(a, q, None, 1) == -22, "nv: wq_queue null fn = -22");
    t.check(exports::kapi_wq_queue(a, 0xdead_0000, Some(kt_nv_work), 1) == -1, "nv: wq_queue on an unknown handle refused");
    KT_NV_WORK.store(0, Ordering::SeqCst);
    t.check(exports::kapi_wq_queue(a, q, Some(kt_nv_work), 5) == 0 && exports::kapi_wq_flush(a, q) == 0, "nv: wq_queue + flush ok");
    t.check(KT_NV_WORK.load(Ordering::SeqCst) == 5, "nv: queued work ran with its ctx before flush returned");
    t.check(exports::kapi_wq_destroy(a, q) == 0 && registry::reg_count(a) == 0, "nv: wq_destroy ok and drops the record");
    t.check(exports::kapi_wq_queue(a, q, Some(kt_nv_work), 1) == -1, "nv: wq_queue after destroy refused");
    let q2 = exports::kapi_wq_create(a, b"ktnv2".as_ptr(), 5);
    t.check(q2 != 0 && exports::kapi_wq_queue(a, q2, Some(kt_nv_work), 10) == 0, "nv: second queue accepts work");
    t.check(registry::release_all(a) && registry::reg_count(a) == 0, "nv: failed init destroys the queue (work run out) and drops the record");
    t.check(KT_NV_WORK.load(Ordering::SeqCst) == 15, "nv: release ran the pending work");
    t.check(exports::kapi_wq_queue(a, q2, Some(kt_nv_work), 1) == -1, "nv: released queue handle refused");
    if sched::workqueue::system().is_some() {
        t.check(exports::kapi_wq_queue_system(a, Some(kt_nv_work), 100) == 0 && exports::kapi_wq_flush_system(a) == 0
                && KT_NV_WORK.load(Ordering::SeqCst) == 115, "nv: system queue round trip");
    }
    t.check(exports::kapi_wq_queue_system(KmodId(60049), Some(kt_nv_work), 1) == -19 || sched::workqueue::system().is_none(),
            "nv: system queue refuses a module with no gate");

    // task info and irq context
    t.check(exports::kapi_current_euid() == sched::current_euid() as u32 && exports::kapi_current_tgid() == sched::current_tgid() as u32, "nv: task info matches sched");
    t.check(exports::kapi_exe_path(core::ptr::null_mut(), 8) == -22, "nv: exe_path null buffer = -22");
    let mut pb = [0u8; 64];
    let _ = exports::kapi_exe_path(pb.as_mut_ptr(), pb.len());
    t.check(!exports::kapi_in_irq() && exports::kapi_atomic_depth() == sched::irqctx::atomic_depth(), "nv: irq context queries agree with sched");
    t.check(exports::kapi_sleep_forbidden_reason(core::ptr::null_mut(), 4) == -22, "nv: sleep_forbidden_reason null = -22");
    t.check((exports::kapi_sleep_forbidden_reason(pb.as_mut_ptr(), pb.len()) == 0) == sched::irqctx::sleep_forbidden_reason().is_none(), "nv: sleep_forbidden_reason agrees");
    let t0 = exports::kapi_realtime_ns();
    exports::kapi_sleep_ns(1_000_000);
    exports::kapi_cond_resched();
    t.check(exports::kapi_active_cpu_count() >= 1 && exports::kapi_realtime_ns() >= t0, "nv: sleep_ns/cond_resched/cpu count/realtime");

    // address space facts and the atomic pool
    let mut ks = [0u64; 3];
    exports::kapi_kva_stats(ks.as_mut_ptr());
    exports::kapi_kva_stats(core::ptr::null_mut());
    t.check(exports::kapi_phys_end() > 0 && exports::kapi_max_order() as usize == mm::buddy::MAX_ORDER && !exports::kapi_kva_in_window(0), "nv: phys_end/max_order/kva_in_window");
    let ap = exports::kapi_atomic_alloc(64, 16);
    if !ap.is_null() {
        t.check(exports::kapi_atomic_free(ap), "nv: atomic_free of a pool block");
    }
    let mut local = 0u64;
    t.check(!exports::kapi_atomic_free(&mut local as *mut u64 as *mut u8) && !exports::kapi_atomic_free(core::ptr::null_mut()), "nv: atomic_free refuses a pointer the pool does not own");

    // console hold and scanout: single holder, only the holder releases, teardown hands it back
    t.check(exports::kapi_fb_hw_hold(KmodId(60049), true) == -19, "nv: fb_hw_hold without a live module = -19");
    t.check(exports::kapi_fb_hw_hold(a, true) == 0 && exports::kapi_fb_hw_held(), "nv: fb_hw_hold(on) holds");
    t.check(exports::kapi_fb_hw_hold(b, true) == -16, "nv: a second owner cannot take the hold (-16)");
    t.check(exports::kapi_fb_hw_hold(b, false) == -1 && exports::kapi_fb_hw_held(), "nv: a non-holder cannot release the hold (-1)");
    t.check(exports::kapi_fb_hw_hold(a, false) >= 0 && !exports::kapi_fb_hw_held() && registry::reg_count(a) == 0, "nv: holder releases, record dropped");
    t.check(exports::kapi_fb_hw_hold(a, true) == 0 && registry::release_all(a) && !exports::kapi_fb_hw_held(), "nv: failed init gives the hold back");
    t.check(exports::kapi_fb_scanout_claim(a, 77) == 0 && exports::kapi_fb_scanout_claim(b, 78) == -16, "nv: scanout single holder");
    t.check(exports::kapi_fb_scanout_release(b, 0) == -1, "nv: scanout release by a non-holder refused");
    t.check(exports::kapi_fb_scanout_release(a, 0) == 0 && registry::reg_count(a) == 0, "nv: scanout holder releases");
    t.check(exports::kapi_fb_scanout_claim(a, 79) == 0 && registry::release_all(a), "nv: failed init gives the scanout back");
    t.check(exports::kapi_fb_scanout_claim(b, 80) == 0 && exports::kapi_fb_scanout_release(b, 0) == 0, "nv: scanout free again after teardown");
    registry::release_all(b);

    // nvrm_state answers only to the module named `nvidia`
    let was = sched::nvrm_state::get();
    t.check(exports::kapi_nvrm_state_set(a, 2) == -1 && sched::nvrm_state::get() == was, "nv: nvrm_state_set from another module refused");
    let mut nm = [0u8; 32];
    nm[..6].copy_from_slice(b"nvidia");
    if let Some(id) = registry::add(nm, 0, 0, 0, false) {
        t.check(exports::kapi_nvrm_state_set(id, 9) == -22, "nv: nvrm_state_set bad value = -22");
        t.check(exports::kapi_nvrm_state_set(id, 1) == 0 && sched::nvrm_state::get() == 1, "nv: nvrm_state_set by `nvidia` ok");
        t.check(exports::kapi_nvrm_state_finish_probing(id, 3) == 0 && sched::nvrm_state::get() == 3, "nv: finish_probing PROBING -> FAILED");
        sched::nvrm_state::set(was);
        registry::remove(id);
    } else { t.skip("nvidia registry name taken"); }

    // late-start / kexec hooks: one late-start per owner, one kexec slot, cleared on teardown
    t.check(exports::kapi_late_start_register(a, None) == -22 && exports::kapi_gpu_kexec_register(a, None) == -22, "nv: hook register null = -22");
    t.check(exports::kapi_late_start_register(KmodId(60049), Some(kt_nv_late)) == -19, "nv: late_start without a live module = -19");
    t.check(exports::kapi_late_start_register(a, Some(kt_nv_late)) == 0 && exports::kapi_late_start_register(a, Some(kt_nv_late)) == -16, "nv: late_start once per owner");
    t.check(exports::kapi_gpu_kexec_register(a, Some(kt_nv_kexec)) == 0 && exports::kapi_gpu_kexec_register(b, Some(kt_nv_kexec)) == -16, "nv: kexec hook single slot");
    t.check(drivers::gpu_hooks::owned_counts(a.0) == (1, 1), "nv: hooks recorded");
    t.check(registry::release_all(a) && drivers::gpu_hooks::owned_counts(a.0) == (0, 0), "nv: teardown clears both hooks");
    t.check(exports::kapi_gpu_kexec_register(b, Some(kt_nv_kexec)) == 0, "nv: kexec slot free again after teardown");
    registry::release_all(b);

    // rsdp, klog, drm stats
    let r0 = exports::kapi_rsdp_phys();
    exports::set_rsdp_phys(0xe0000);
    t.check(exports::kapi_rsdp_phys() == 0xe0000, "nv: rsdp_phys round trip");
    exports::set_rsdp_phys(r0);
    let (b1, b2) = (exports::kapi_alloc_bo_obj(), exports::kapi_alloc_bo_obj());
    t.check(b1 != b2, "nv: alloc_bo_obj gives fresh ids");
    let mut o = [0u64; 10];
    exports::kapi_fence_wait_stats_take(o.as_mut_ptr());
    t.check(exports::kapi_ext_frame_stats_take(o.as_mut_ptr(), 3) == 3 && exports::kapi_ext_frame_stats_take(o.as_mut_ptr(), 99) == 10
            && exports::kapi_ext_frame_stats_take(core::ptr::null_mut(), 3) == 0, "nv: ext_frame_stats_take clamps to its field count");
    let _ = exports::kapi_sync_file_pending();
    // lane nvkmod: TSC rate, and the owner-checked MSI mask (a vector nobody holds answers -1 to everyone)
    #[cfg(target_arch = "x86_64")]
    t.check(exports::kapi_tsc_khz() > 100_000, "nv: kapi_tsc_khz reports the calibrated TSC rate");
    t.check(exports::kapi_msi_set_masked(a, 0x77, 1) == -1 && exports::kapi_msi_set_masked(b, 0x77, 0) == -1,
            "nv: msi_set_masked on a vector the caller does not hold = -1");
}

// ── irqpanic ────────────────────────────────────────────────────────────────

extern "C" fn irqpanic_cb(_c: usize) { panic!("ktest irqpanic: panic from IRQ context"); }

/// Opt-in, never returns: panics from an hrtimer IRQ callback so the panic text
/// can be checked on the framebuffer without the console kick ever running.
fn t_irqpanic() -> T {
    let t = T::new("irqpanic");
    // Let userspace finish booting so the panic text is the last thing drawn.
    kthread::msleep(60_000);
    say!("irqpanic: arming");
    let tm = HrTimer::new(irqpanic_cb, 0, TimerMode::Irq);
    tm.start(5_000_000, 0);
    kthread::msleep(2000);
    t
}

// ── pinrace: pin/unpin vs sharers ────────────────────────────────────────────
// Opt-in (`ktest=pinrace`). A frame with two mappers (refs 2) is pinned/unpinned in a loop on two CPUs while two
// other CPUs call `sharers`, the answer every COW / mprotect / mremap decision compares to 1. A pin is not
// another mapper, so the answer must be 2 at every instant (1 would let a sibling map the frame writable);
// an unrelated pin holds PIN_TOTAL > 0 so `sharers` takes its pin-aware path.
fn t_pinrace() -> T {
    let mut t = T::new("pinrace");
    let (Some(f), Some(g)) = (mm::buddy::alloc(0), mm::buddy::alloc(0)) else { t.skip("no memory"); return t; };
    mm::pageref::inc(f);
    mm::pageref::pin(g);
    t.check(mm::pageref::sharers(f) == 2 && mm::pageref::sharers(g) == 1, "baseline sharers");
    let stop = Arc::new(AtomicBool::new(false));
    let bad = Arc::new(AtomicU64::new(0));
    let ops = Arc::new(AtomicU64::new(0));
    let mut ths = Vec::new();
    for i in 0..4 {
        let (stop, bad, ops) = (stop.clone(), bad.clone(), ops.clone());
        let th = kthread::spawn("ktest-pinrace", move || {
            let t0 = now();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) && now() - t0 < 2_000_000_000 {
                n = n.wrapping_add(1);
                if n & 0x3ff == 0 { kthread::msleep(1); } // let the other CPUs' work and the timer run
                if i < 2 {
                    mm::pageref::pin(f);
                    mm::pageref::unpin(f);
                } else if mm::pageref::sharers(f) != 2 {
                    bad.fetch_add(1, Ordering::Relaxed);
                }
                ops.fetch_add(1, Ordering::Relaxed);
            }
        });
        match th { Some(th) => ths.push(th), None => t.check(false, "spawn") }
    }
    let a = now();
    while now() - a < 2_200_000_000 { kthread::msleep(10); }
    stop.store(true, Ordering::Relaxed);
    for th in &ths { t.check(th.join_timeout(2_000_000_000), "join"); }
    t.check(bad.load(Ordering::Relaxed) == 0, &format!("sharers(F) stayed 2 ({} bad of {} ops)", bad.load(Ordering::Relaxed), ops.load(Ordering::Relaxed)));
    t.check(mm::pageref::get(f) == 2 && mm::pageref::sharers(f) == 2 && !mm::pageref::is_pinned(f), "counts back to baseline");
    mm::pageref::unpin(g);
    mm::pageref::unref_or_free(g, 0);
    mm::pageref::unref_or_free(f, 0);
    mm::pageref::unref_or_free(f, 0);
    t
}

// ── kvmmem: pin_user_page / unpin / range-invalidate hook / MADV_DONTFORK ─────
// Opt-in (`ktest=kvmmem`). Uses a private AddressSpace (never installed), so it
// needs no user process: pages fault in through the same code the fault path uses.
static KVMMEM_CALLS: AtomicUsize = AtomicUsize::new(0);
/// A file system that wants its sleeping `page_mkwrite` (no server behind it; the test calls the mm side by hand).
struct MkFs;
static MKFS: MkFs = MkFs;
impl fscore::fast::FastFs for MkFs {
    fn pread(&self, _port: u32, _fid: u64, _dst: *mut u8, _len: usize, _pos: u64, _pid: u32) -> Option<isize> { None }
    fn page_mkwrite_sleeps(&self, _port: u32, _ino: u64) -> bool { true }
}

/// `ktest=mkwrite`: the two halves of a write fault that needs a sleeping `page_mkwrite`, with everything that can happen
/// to the page and the mapping in between.
fn t_mkwrite() -> T {
    use mm::pagecache as pc;
    use mm::paging::PageFlags;
    use mm::vmm::{AddressSpace, Fault, FaultPlan};
    extern "C" { fn arch_alloc_page_table_root() -> usize; }
    const P: usize = 4096;
    let mut t = T::new("mkwrite");
    let root = unsafe { arch_alloc_page_table_root() };
    let port = ipc::port::create(0).unwrap_or(0);
    if root == 0 || port == 0 { t.skip("no page table root or port"); return t; }
    let sb = fscore::SbId(0x7f_fff0);
    fscore::fast::attach(port, sb, &MKFS);
    let Some(cap) = crate::syscall::mmap_file_register(port, sb, 5, crate::syscall::MapVia { mnt: (0, 0), port }) else { t.check(false, "register the file"); return t };
    let key = fscore::fast::key_of(sb, 5).unwrap_or(0);
    pc::set_size(key, 4 * P as u64);
    let fill = |pg: u64| -> bool {
        let Some((tok, 1)) = pc::begin_fill(key, pg, 1) else { return false };
        match mm::buddy::alloc(0) { Some(f) => pc::end_fill(key, tok, pg, &[f], P) == 1, None => false }
    };
    let clean = || { let mut v = Vec::new(); pc::take_dirty(key, key, true, 16, &mut v); for d in &v { pc::writeback_done(d, true); } };
    t.check(fill(0) && fill(1) && fill(2), "three cached pages");
    let mut a = AddressSpace::new(root);
    let base = 0x5000_0000usize;
    let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
    t.check(a.map_shared_file(base, 4 * P, flags, cap, 0), "shared mapping of 4 pages");

    let plan = |a: &mut AddressSpace, va: usize| match a.plan_user_page_fault(va, true) { FaultPlan::Mkwrite(p) => Some(p), _ => None };
    let p = plan(&mut a, base);
    t.check(p.is_some() && pc::dirty_in(key, key) == 0, "first store asks the file system, page clean");
    t.check(plan(&mut a, base).is_some(), "a second thread is asked too (no permission is left behind)");
    t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && pc::dirty_in(key, key) == 1, "second half dirties the page");

    clean();
    a.wrprotect_cached(key, &[0]);
    t.check(pc::dirty_in(key, key) == 0, "written back");
    let p = plan(&mut a, base);
    let frame = a.virt_to_phys(base).unwrap_or(0) & !(P - 1);
    t.check(p.is_some() && pc::mark_dirty(key, 0, frame), "asked again; dirtied by someone else meanwhile");
    clean();
    t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && pc::dirty_in(key, key) == 0, "cleaned in between: the old answer does not count");
    let p = plan(&mut a, base);
    t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && pc::dirty_in(key, key) == 1, "asked once more, then dirty");
    // a page dirtied before the call and cleaned during it
    a.wrprotect_cached(key, &[0]);
    let p = plan(&mut a, base);
    clean();
    t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && pc::dirty_in(key, key) == 0, "dirty at the start, cleaned during the call: not dirtied");

    let p = plan(&mut a, base + P);
    t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && pc::dirty_in(key, key) == 0, "the answer for one page does not serve another");
    let p = plan(&mut a, base + P);
    a.unmap_range(base + P, P);
    t.check(p.map_or(false, |p| a.finish_mkwrite(base + P, &p) == Fault::Segv) && pc::dirty_in(key, key) == 0, "unmapped during the call: SIGSEGV");
    let p = plan(&mut a, base + 2 * P);
    pc::truncate(key, 2 * P as u64);
    t.check(p.map_or(false, |p| a.finish_mkwrite(base + 2 * P, &p) == Fault::Handled) && pc::dirty_in(key, key) == 0, "truncated during the call: nothing dirty in the file");

    pc::set_size(key, 4 * P as u64);
    let va = base + 3 * P;
    let r = match a.plan_user_page_fault(va, true) { FaultPlan::Read(r) => Some(r), _ => None };
    t.check(r.is_some() && fill(3), "uncached page: read first");
    let data = alloc::vec![0u8; P];
    t.check(r.map_or(false, |r| a.install_file_fault(&r, &data, P as isize) == Fault::Handled) && !a.nocache_miss
        && a.virt_to_phys(va).is_some() && pc::dirty_in(key, key) == 0, "the read maps it read-only, clean");
    t.check(a.prefault_range(va, 8) == Some(va) && a.prefault_range_ro(va, 8).is_none(), "prefault for a kernel store hands it to the unlocked path");
    t.check(a.page_ready(va, false) && !a.page_ready(va, true), "a clean file page is ready to read, not to write");
    t.check(!a.write_user_buf(va, &[1, 2, 3]) && pc::dirty_in(key, key) == 0, "a locked kernel store is refused, not lost");
    let p = plan(&mut a, va);
    t.check(p.map_or(false, |p| a.finish_mkwrite(va, &p) == Fault::Handled) && a.write_user_buf(va, &[1, 2, 3]) && pc::dirty_in(key, key) == 1, "after the call it goes through, page dirty");
    t.check(a.page_ready(va, true), "and is ready to write");

    clean();

    // Between the holds of a large mprotect: the VMA has its new protection, the PTEs are still the old ones.
    #[cfg(target_arch = "x86_64")]
    let writable = |a: &AddressSpace, va: usize| { let e = mm::paging::leaf_pte(a.root(), va); e != 0 && e & 2 != 0 };
    #[cfg(target_arch = "aarch64")]
    let writable = |a: &AddressSpace, va: usize| { let e = mm::paging::leaf_pte(a.root(), va); e != 0 && e & (1 << 7) == 0 };
    let rw = mm::vmm::PROT_READ | mm::vmm::PROT_WRITE;
    for prot in [mm::vmm::PROT_READ, 0] {
        a.wrprotect_cached(key, &[0]);
        let p = plan(&mut a, base);
        t.check(p.map_or(false, |p| a.finish_mkwrite(base, &p) == Fault::Handled) && writable(&a, base), "written page, writable");
        t.check(a.mprotect_begin(base, P, prot), "first half of mprotect");
        clean();
        a.wrprotect_cached(key, &[0]);
        t.check(!writable(&a, base), "written back meanwhile: no store without a fault");
        t.check(a.mprotect(base, P, rw) && !writable(&a, base), "writable again: the first store still asks");
    }
    let anon = 0x6000_0000usize;
    let child_root = unsafe { arch_alloc_page_table_root() };
    t.check(child_root != 0 && a.map_lazy(anon, P, flags, false) && a.prefault_range(anon, 8).is_none() && writable(&a, anon), "anonymous page");
    t.check(a.mprotect_begin(anon, P, 0), "first half of mprotect(PROT_NONE)");
    if child_root != 0 {
        let c = mm::cow::clone_as(&mut a, child_root);
        t.check(c.is_some() && mm::paging::leaf_pte(a.root(), anon) == 0, "forked meanwhile: the parent keeps no entry of the shared page");
    }
    clean();
    drop(a);
    crate::syscall::mmap_file_ref(cap, false);
    pc::drop_file(key);
    fscore::fast::detach(port);
    ipc::port::close(port);
    t
}

/// `ktest=pctrunc`: a truncate against fills in flight and against a size read before it (`mm::pagecache`), on a file of
/// several drop chunks (128 pages each) and several publish chunks (64). Also a page held for a fault against reclaim.
fn t_pctrunc() -> T {
    use mm::pagecache as pc;
    const P: usize = 4096;
    const N: usize = 300;
    let mut t = T::new("pctrunc");
    let Some(key) = fscore::fast::key_of(fscore::SbId(0x7f_fff1), 5) else { t.skip("no key"); return t };
    let mut frames: Vec<usize> = Vec::new();
    for _ in 0..N { match mm::buddy::alloc(0) { Some(f) => frames.push(f), None => break } }
    if frames.len() != N { for f in frames { mm::buddy::free(f, 0); } t.skip("no memory"); return t; }
    let present = |from: usize| (from..N).filter(|&pg| pc::pin_page(key, pg as u64).map(|f| pc::unpin(&[f])).is_some()).count();
    pc::drop_file(key);
    pc::set_size(key, (N * P) as u64);
    let old = pc::shrink_seq(key);
    let fill = pc::begin_fill(key, 0, N);
    t.check(fill.map_or(false, |f| f.1 == N), "placeholders for the whole file");
    pc::truncate(key, (10 * P + 5) as u64);
    let tok = fill.map_or(0, |f| f.0);
    t.check(pc::end_fill(key, tok, 0, &frames, N * P) == 10, "a fill from before the truncate publishes only whole pages before the new end");
    t.check(present(0) == 10, "no other page is there");
    t.check(!pc::set_size_if(key, (N * P) as u64, old) && pc::file_size(key) == Some((10 * P + 5) as u64), "a size read before the truncate is refused");
    t.check(!pc::note_grown_if(key, (N * P) as u64, old), "so is the end of a write from before it");
    t.check(pc::begin_fill(key, 11, 1).is_none(), "nothing can be filled past the end");
    let now = pc::shrink_seq(key);
    t.check(pc::set_size_if(key, 1, now) && pc::file_size(key) == Some((10 * P + 5) as u64), "a refresh never lowers the size");
    t.check(pc::set_size_if(key, (N * P) as u64, now) && pc::file_size(key) == Some((N * P) as u64), "a fresh size is taken");
    // Cached to the end, then cut: every page of every chunk goes.
    let fill = pc::begin_fill(key, 10, N - 10);
    let more: Vec<usize> = (10..N).filter_map(|_| mm::buddy::alloc(0)).collect();
    if more.len() == N - 10 {
        t.check(fill.map_or(0, |f| pc::end_fill(key, f.0, 10, &more, N * P)) == N - 10 && present(0) == N, "the whole file cached");
    } else { for f in more { mm::buddy::free(f, 0); } }
    pc::truncate(key, P as u64);
    t.check(present(1) == 0 && present(0) == 1, "a truncate over several chunks leaves nothing behind it");
    // Entries that `emergency_reclaim` emptied are not what a short look for room is spent on: one that begins in front of them
    // finds the page behind them. The file counts as deleted, so its pages go at the first look.
    let one = |pg: usize| match (pc::begin_fill(key, pg as u64, 1), mm::buddy::alloc(0)) {
        (Some((tok, 1)), Some(f)) => pc::end_fill(key, tok, pg as u64, &[f], P) == 1,
        (f, m) => { if let Some((tok, n)) = f { pc::abort_fill(key, tok, pg as u64, n); } if let Some(m) = m { mm::buddy::free(m, 0); } false }
    };
    let mut reached = false;
    for _ in 0..3 { // others make room, too, and may move the place where the next look begins
        pc::drop_file(key);
        pc::set_size(key, (N * P) as u64);
        pc::set_orphan(key);
        let filled = (0..N).filter(|&pg| one(pg)).count();
        for _ in 0..100 { if present(0) == 0 { break; } pc::emergency_reclaim(usize::MAX); }
        if filled != N || present(0) != 0 || !one(0) || !one(N - 1) { continue; }
        for _ in 0..100_000 { if pc::pin_page(key, 0).map(|f| pc::unpin(&[f])).is_none() { break; } pc::reclaim_scan(1, 1); }
        pc::reclaim_scan(1, 1);
        if present(0) == 0 { reached = true; break; }
    }
    t.check(reached, "a short look for room gets past emptied entries");
    pc::drop_file(key);
    pc::set_size(key, P as u64);
    t.check(one(0), "a page to make room of");
    // A page that a fault waits for (`pc::hold`): what makes room leaves it, a truncate does not.
    let fill1 = || match (pc::begin_fill(key, 0, 1), mm::buddy::alloc(0)) {
        (Some((tok, 1)), Some(f)) => pc::end_fill(key, tok, 0, &[f], P) == 1,
        (f, m) => { if let Some((tok, n)) = f { pc::abort_fill(key, tok, 0, n); } if let Some(m) = m { mm::buddy::free(m, 0); } false }
    };
    let there = || pc::pin_page(key, 0).map(|f| pc::unpin(&[f])).is_some();
    // One call looks at no more than twice the pages cached when it began (a used page goes on the second look). Programs start
    // while this runs: pages they read in meanwhile use up that look, and the call may end before it reaches this page. So a call
    // counts only if nothing was read in during it.
    let goes = || {
        for _ in 0..200 {
            let fills = pc::COUNTERS.fills.load(Ordering::Relaxed);
            let freed = pc::reclaim_pages(usize::MAX);
            if !there() { return true; }
            kthread::msleep(10); // a fill is counted a moment after its pages are there
            let new = pc::COUNTERS.fills.load(Ordering::Relaxed) - fills;
            say!("pctrunc: still there: {} pages freed, {} read in meanwhile", freed, new);
            if new == 0 { return false; }
        }
        false
    };
    t.check(goes(), "a clean page goes when room is made");
    pc::set_size(key, P as u64);
    match pc::hold(key, 0) {
        Some(h) => {
            t.check(!pc::hold_seen(&h), "held before it is read");
            t.check(fill1() && pc::hold_seen(&h), "read in");
            for _ in 0..3 { pc::reclaim_pages(usize::MAX); pc::emergency_reclaim(usize::MAX); }
            t.check(there(), "a held page stays");
            pc::truncate(key, 0);
            t.check(!there() && pc::hold_seen(&h), "a truncate takes it");
            pc::set_size(key, P as u64);
            t.check(fill1(), "read in again");
            pc::unhold(h);
            t.check(goes(), "released, it goes like any other");
        }
        None => t.check(false, "a hold"),
    }
    let mut hs: Vec<pc::Hold> = Vec::new();
    while let Some(h) = pc::hold(key, 0) { hs.push(h); if hs.len() > 1000 { break; } }
    let n = hs.len();
    for h in hs { pc::unhold(h); }
    t.check((1..=1000).contains(&n) && pc::hold(key, 0).map(pc::unhold).is_some(), "holds are limited, and free again after use");
    // An inode that is gone: its number may come back as another file.
    pc::set_size(key, P as u64);
    let s = pc::shrink_seq(key);
    pc::drop_file(key);
    t.check(!pc::set_size_if(key, P as u64, s) && pc::file_size(key).is_none(), "a size of the dropped file is refused");
    t
}

static KVMMEM_AS: AtomicUsize = AtomicUsize::new(0);
static KVMMEM_BYTES: AtomicUsize = AtomicUsize::new(0);
fn kvmmem_hook(as_id: usize, _va: usize, len: usize) {
    if as_id == KVMMEM_AS.load(Ordering::Relaxed) {
        KVMMEM_CALLS.fetch_add(1, Ordering::Relaxed);
        KVMMEM_BYTES.fetch_add(len, Ordering::Relaxed);
    }
}

/// Write-back makes a page read-only again: the hook hears of that page and of no other.
fn t_kvmmem_writeback(t: &mut T, a: &mut mm::vmm::AddressSpace, told: impl Fn() -> (usize, usize)) {
    use mm::pagecache as pc;
    use mm::paging::PageFlags;
    use mm::vmm::{Fault, FaultPlan};
    const P: usize = 4096;
    let port = ipc::port::create(0).unwrap_or(0);
    if port == 0 { t.check(false, "a port"); return; }
    let sb = fscore::SbId(0x7f_fff1);
    fscore::fast::attach(port, sb, &MKFS);
    let Some(cap) = crate::syscall::mmap_file_register(port, sb, 6, crate::syscall::MapVia { mnt: (0, 0), port }) else { t.check(false, "register the file"); return };
    let key = fscore::fast::key_of(sb, 6).unwrap_or(0);
    pc::set_size(key, 3 * P as u64);
    let filled = (0..3).all(|pg| match (pc::begin_fill(key, pg, 1), mm::buddy::alloc(0)) {
        (Some((tok, 1)), Some(f)) => pc::end_fill(key, tok, pg, &[f], P) == 1,
        _ => false,
    });
    let base = 0x7000_0000usize;
    let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
    t.check(filled && a.map_shared_file(base, 3 * P, flags, cap, 0), "shared mapping of a file");
    let stored = [base, base + 2 * P].iter().all(|&va| match a.plan_user_page_fault(va, true) {
        FaultPlan::Mkwrite(p) => a.finish_mkwrite(va, &p) == Fault::Handled,
        _ => false,
    });
    t.check(stored && pc::dirty_in(key, key) == 2, "two of its pages written");
    let (c, b) = told();
    t.check(a.wrprotect_cached(key, &[1]) == 0 && told() == (c, b), "write-back of a page never written: no call");
    t.check(a.wrprotect_cached(key, &[0, 1, 2]) == 2 && told() == (c + 2, b + 2 * P), "write-back calls the hook for the pages it protects");
    let mut v = Vec::new();
    pc::take_dirty(key, key, true, 16, &mut v);
    for d in &v { pc::writeback_done(d, true); }
    a.unmap_range(base, 3 * P);
    crate::syscall::mmap_file_ref(cap, false);
    pc::drop_file(key);
    fscore::fast::detach(port);
    ipc::port::close(port);
}

#[cfg(not(all(feature = "mod-kvm", not(feature = "drv-kvm"))))]
fn t_kvmgen() -> T { let mut t = T::new("kvmgen"); t.skip("KVM is not a module in this kernel"); t }

/// Stands for a loaded file system whose write-back ends in the KVM hook: the generation of no loaded module.
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
const KVMGEN_FOREIGN: u16 = u16::MAX;
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
static KVMGEN_UNPINNED: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
static KVMGEN_LOST: AtomicBool = AtomicBool::new(false);

#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
static KVMGEN_PUTS: AtomicUsize = AtomicUsize::new(0);

/// The object-put hook (an fd of a VM or vCPU closed; the last one tears the VM down), called the same way.
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
fn kvmgen_put(id: u32) {
    let _other = sched::kmodgen::Entered::enter(KVMGEN_FOREIGN);
    crate::kvm_slot::obj_put_tramp(id);
    KVMGEN_PUTS.fetch_add(1, Ordering::Relaxed);
    if sched::kmodgen::get() != KVMGEN_FOREIGN { KVMGEN_LOST.store(true, Ordering::Relaxed); }
}

/// The vfs hooks for KVM objects with `put` as the middle one.
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
fn kvmgen_obj_hooks(put: fn(u32)) {
    vfs_server::set_kvm_hooks(crate::kvm_slot::obj_get_tramp, put, crate::kvm_slot::obj_count_tramp);
}

/// The range-invalidate hook of the kvm module, called from inside another module.
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
fn kvmgen_hook(as_id: usize, va: usize, len: usize) {
    let _other = sched::kmodgen::Entered::enter(KVMGEN_FOREIGN);
    let before = mm::pageref::pinned_total();
    crate::kvm_slot::range_invalidate_tramp(as_id, va, len);
    KVMGEN_UNPINNED.fetch_add(before.saturating_sub(mm::pageref::pinned_total()), Ordering::Relaxed);
    if sched::kmodgen::get() != KVMGEN_FOREIGN { KVMGEN_LOST.store(true, Ordering::Relaxed); }
}

/// The kernel calls the kvm module from inside another module: the module's own calls back must not be refused, or pins of
/// guest RAM leak and stale stage-2 translations stay. kvmgentest.py runs a guest and takes its RAM away meanwhile; the
/// guest's process then exits, which puts its objects.
#[cfg(all(feature = "mod-kvm", not(feature = "drv-kvm")))]
fn t_kvmgen() -> T {
    use crate::kvm_slot;
    extern "C" { fn kapi_kvm_eventfd(owner: kmod_abi::KmodId, op: u32, slot: usize); }
    let mut t = T::new("kvmgen");
    let end = now() + 240_000_000_000;
    while kvm_slot::owner().is_none() && now() < end { kthread::msleep(100); }
    let Some(owner) = kvm_slot::owner() else { t.skip("the kvm module is not loaded (modules.load=kvm, a CPU that has it)"); return t };
    t.check(owner != 0, "the module's generation is known");
    let r0 = kvm_slot::refused();
    t.check(r0 == 0, "no call of the module refused so far");
    // That a refusal shows at all: operation 99 does nothing, let through or not.
    {
        let _other = sched::kmodgen::Entered::enter(KVMGEN_FOREIGN);
        unsafe { kapi_kvm_eventfd(kmod_abi::KmodId(owner), 99, 0) };
    }
    let r1 = kvm_slot::refused();
    t.check(r1 == r0 + 1, "a call under a foreign generation is refused and counted");
    mm::vmm::set_range_invalidate_hook(kvmgen_hook);
    kvmgen_obj_hooks(kvmgen_put);
    say!("kvmgen: ready");
    let end = now() + 300_000_000_000;
    // Until the guest RAM was taken away and the guest's process closed its last object.
    let done = || KVMGEN_UNPINNED.load(Ordering::Relaxed) != 0 && KVMGEN_PUTS.load(Ordering::Relaxed) != 0 && kvm_slot::obj_count_tramp() == 0;
    while !done() && kvm_slot::refused() == r1 && now() < end { kthread::msleep(100); }
    mm::vmm::set_range_invalidate_hook(kvm_slot::range_invalidate_tramp);
    kvmgen_obj_hooks(kvm_slot::obj_put_tramp);
    let puts = KVMGEN_PUTS.load(Ordering::Relaxed);
    t.check(puts > 0 && kvm_slot::obj_count_tramp() == 0, &format!("the guest's objects put from inside another module ({} puts)", puts));
    let (n, r) = (KVMGEN_UNPINNED.load(Ordering::Relaxed), kvm_slot::refused() - r1);
    t.check(n > 0, &format!("guest RAM unpinned from inside another module ({} pages)", n));
    t.check(r == 0, &format!("no call of the module refused there ({} refused)", r));
    t.check(!KVMGEN_LOST.load(Ordering::Relaxed), "the other module's generation is back after the call");
    t
}

fn t_kvmmem() -> T {
    use mm::vmm::AddressSpace;
    use mm::paging::PageFlags;
    extern "C" { fn arch_alloc_page_table_root() -> usize; }
    let mut t = T::new("kvmmem");
    let root = unsafe { arch_alloc_page_table_root() };
    if root == 0 { t.skip("no page table root"); return t; }
    let mut as_ = AddressSpace::new(root);
    KVMMEM_AS.store(root, Ordering::Relaxed);
    mm::vmm::set_range_invalidate_hook(kvmmem_hook);
    let base = 0x5000_0000usize;
    let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
    t.check(as_.map_lazy(base, 4 * 4096, flags, false), "map 4 lazy pages");

    // pin faults in and takes a reference
    let p0 = as_.pin_user_page(base, true);
    t.check(p0.is_some(), "pin_user_page(write) faults the page in");
    let p0 = p0.unwrap_or(0);
    t.check(mm::pageref::get(p0) == 2, "pin adds one reference (2)");
    t.check(as_.pin_user_page(base + 0x123, false) == Some(p0), "second pin of the same page returns the same frame");
    t.check(mm::pageref::get(p0) == 3, "refcount 3 after two pins");
    t.check(as_.pin_user_page(base + 8 * 4096, false).is_none(), "pin outside any VMA fails");
    mm::vmm::unpin_user_page(p0);
    mm::vmm::unpin_user_page(p0);
    t.check(mm::pageref::get(p0) == 1, "unpin x2 returns the count to baseline");

    // invalidate hook reaches every path
    let c0 = KVMMEM_CALLS.load(Ordering::Relaxed);
    let _ = as_.mprotect(base, 4096, mm::vmm::PROT_READ);
    t.check(KVMMEM_CALLS.load(Ordering::Relaxed) > c0, "mprotect calls the invalidate hook");
    let c1 = KVMMEM_CALLS.load(Ordering::Relaxed);
    let _ = as_.discard_range(base + 4096, 4096);
    t.check(KVMMEM_CALLS.load(Ordering::Relaxed) > c1, "MADV_DONTNEED (discard_range) calls the hook");

    // a pinned frame outlives unmap_range and is freed by the last unpin
    let p1 = as_.pin_user_page(base + 2 * 4096, true).unwrap_or(0);
    let c2 = KVMMEM_CALLS.load(Ordering::Relaxed);
    let b2 = KVMMEM_BYTES.load(Ordering::Relaxed);
    as_.unmap_range(base, 4 * 4096);
    t.check(KVMMEM_CALLS.load(Ordering::Relaxed) > c2, "unmap_range calls the hook");
    t.check(KVMMEM_BYTES.load(Ordering::Relaxed) - b2 >= 4 * 4096, "hook covers the unmapped range");
    t.check(p1 != 0 && mm::pageref::get(p1) == 1, "pinned frame still referenced (not freed) after unmap");
    mm::vmm::unpin_user_page(p1); // last reference: frame goes back to the buddy

    // an EAGER (contiguous buddy block) VMA: a pin converts it to per-page frames, so unmap_range
    // drops the owner's reference and the pinned frame survives until the unpin (it used to free
    // the whole block under the pin: the device then wrote into reallocated memory)
    let eb = 0x6000_0000usize;
    t.check(as_.map(eb, 4 * 4096, flags), "map 4 eager pages");
    let pe = as_.pin_user_page(eb + 4096, true).unwrap_or(0);
    t.check(pe != 0 && mm::pageref::is_pinned(pe), "pin in an eager VMA");
    as_.unmap_range(eb, 4 * 4096);
    t.check(pe != 0 && mm::pageref::is_pinned(pe) && mm::pageref::get(pe) == 1, "pinned frame of an eager VMA survives unmap (only the pin holds it)");
    mm::vmm::unpin_user_page(pe);
    t.check(pe != 0 && !mm::pageref::is_pinned(pe) && mm::pageref::pinned_total() == 0, "unpin releases it");

    // A fork copies a pinned page. Without memory for that copy the fork fails, and the pages it had already made read-only
    // are writable again at the parent's next store: every pin turns an eager VMA into a per-page one first, which fork marks
    // copy-on-write before it touches a page.
    let fork_root = if mm::kfail::ENABLED.load(Ordering::Relaxed) { unsafe { arch_alloc_page_table_root() } } else { 0 };
    if fork_root != 0 {
        for (dma, what) in [(false, "a hypervisor's pin"), (true, "a device's pin")] {
            let child_root = if dma { unsafe { arch_alloc_page_table_root() } } else { fork_root };
            t.check(child_root != 0 && as_.map(eb, 4 * 4096, flags), "map 4 eager pages to fork");
            if child_root == 0 { break; }
            let p = if dma { as_.pin_user_page_dma(eb + 2 * 4096, true) } else { as_.pin_user_page(eb + 2 * 4096, true) };
            t.check(p.is_some() && as_.find(eb).map_or(false, |r| r.lazy), &format!("{} makes the VMA per-page", what));
            let armed = mm::kfail::command(sched::current_tgid() as u32, b"pages").is_ok();
            let child = mm::cow::clone_as(&mut as_, child_root);
            let _ = mm::kfail::command(sched::current_tgid() as u32, b"0");
            t.check(armed && child.is_none(), "no memory for the copy of the pinned page: the fork fails");
            drop(child);
            t.check(!mm::paging::user_writable(root, eb) && mm::paging::user_writable(root, eb + 2 * 4096), "it failed after the first pages were read-only");
            t.check((0..4).all(|i| as_.handle_user_page_fault(eb + i * 4096, true) && mm::paging::user_writable(root, eb + i * 4096)), "the parent's stores work");
            if let Some(p) = p { mm::vmm::unpin_user_page(p); }
            as_.unmap_range(eb, 4 * 4096);
        }
    }

    // A write pin of a copy-on-write page without memory for the copy: refused. `pinmem` boots with kmem.failinj=1.
    let ro = 0x7000_0000usize;
    match mm::buddy::alloc(0) {
        Some(f) if mm::kfail::ENABLED.load(Ordering::Relaxed) => {
            let tg = sched::current_tgid() as u32;
            mm::pageref::inc(f); // ours, as the file's; the first one goes to the mapping
            t.check(as_.map_private_vmo_frames(ro, &[f], flags), "map a shared frame privately");
            // Nothing but the pins until page allocations work again: a report may allocate.
            let armed = mm::kfail::command(tg, b"pages").is_ok();
            let w = as_.pin_user_page(ro, true);
            let d = as_.pin_user_page_dma(ro, true);
            let _ = mm::kfail::command(tg, b"0");
            t.check(as_.page_ready(ro, false) && !as_.page_ready(ro, true), "the page is ready to read, not to write");
            let r = as_.pin_user_page(ro, false);
            t.check(armed, "page allocations failed meanwhile");
            t.check(w.is_none() && d.is_none(), "write pin without memory for the copy is refused");
            t.check(r == Some(f), "read pin takes the shared frame");
            for p in [w, d, r].into_iter().flatten() { mm::vmm::unpin_user_page(p); }
            let w = as_.pin_user_page(ro, true);
            t.check(as_.page_ready(ro, true), "after the copy it is ready to write");
            t.check(w.map_or(false, |p| p != f), "with memory the write pin gets a private copy");
            t.check(mm::pageref::get(f) == 1, "the shared frame has only its owner left");
            if let Some(p) = w {
                t.check(as_.pin_user_page(ro, true) == Some(p), "a second write pin takes the same copy");
                mm::vmm::unpin_user_page(p); mm::vmm::unpin_user_page(p);
            }
            as_.unmap_range(ro, 4096);
            // The other owner is gone, as after a fork whose child took its copy: still read-only until the next write fault.
            t.check(as_.map_private_vmo_frames(ro, &[f], flags), "map a frame without another owner privately");
            t.check(as_.page_ready(ro, false) && !as_.page_ready(ro, true), "the last owner's read-only page is not ready to write");
            t.check(as_.handle_user_page_fault(ro, true) && as_.page_ready(ro, true) && as_.virt_to_phys(ro) == Some(f), "a write fault makes it writable in place");
            as_.unmap_range(ro, 4096);
            // Without the right to write no fault makes it writable: whoever waits for that would wait for ever.
            t.check(as_.map(ro, 4096, PageFlags::PRESENT | PageFlags::USER | PageFlags::EXECUTE), "map a page to read and execute");
            t.check(as_.find(ro).map_or(false, |r| r.prot == mm::vmm::PROT_READ | mm::vmm::PROT_EXEC), "it is recorded without the right to write");
            as_.unmap_range(ro, 4096);
        }
        Some(f) => { mm::buddy::free(f, 0); say!("kvmmem: kmem.failinj=1 not set, the failed copy is not tested"); }
        None => t.check(false, "a frame for the failed copy"),
    }

    // MADV_DONTFORK marks the VMA; DOFORK clears it
    t.check(as_.map_lazy(base, 4 * 4096, flags, false), "remap 4 lazy pages");
    // a hole punched into the file behind a mapping: its pages are told, no others (an object id nobody has)
    as_.set_vmo(base, u64::MAX, 0);
    let (c3, b3) = (KVMMEM_CALLS.load(Ordering::Relaxed), KVMMEM_BYTES.load(Ordering::Relaxed));
    as_.zap_backing(0, u64::MAX, 4096, 2 * 4096);
    t.check(KVMMEM_CALLS.load(Ordering::Relaxed) == c3 + 1 && KVMMEM_BYTES.load(Ordering::Relaxed) - b3 == 4096, "a hole in the file calls the hook for its page");
    as_.set_vmo(base, 0, 0);
    t.check(as_.set_dontfork(base + 4096, 2 * 4096, true) == 0, "set_dontfork on the middle pages");
    let df = |a: &AddressSpace, va| a.find(va).map_or(false, |r| r.map_flags & mm::vmm::MAP_DONTFORK != 0);
    t.check(!df(&as_, base) && df(&as_, base + 4096) && df(&as_, base + 2 * 4096) && !df(&as_, base + 3 * 4096), "only the middle range is DONTFORK");
    t.check(as_.set_dontfork(base + 4096, 2 * 4096, false) == 0 && !df(&as_, base + 4096), "DOFORK clears it");
    t.check(as_.set_dontfork(base, 16 * 4096, true) == -12 && df(&as_, base), "DONTFORK over a partly unmapped range: ENOMEM, mapped part still applied");

    // one page changes: a store takes a private copy of a page shared since a fork
    let told = || (KVMMEM_CALLS.load(Ordering::Relaxed), KVMMEM_BYTES.load(Ordering::Relaxed));
    let cb = 0x6000_0000usize;
    let child_root = unsafe { arch_alloc_page_table_root() };
    t.check(child_root != 0 && as_.map_lazy(cb, 2 * 4096, flags, false) && as_.prefault_range(cb, 2 * 4096).is_none(), "two pages to share");
    if child_root != 0 {
        let child = mm::cow::clone_as(&mut as_, child_root);
        let old = as_.pin_user_page(cb, false).unwrap_or(0);
        t.check(child.is_some() && old != 0 && mm::pageref::sharers(old) == 2, "read pin of a page shared with a child");
        let (c, b) = told();
        let done = as_.prefault_range(cb, 8).is_none();
        t.check(done && as_.virt_to_phys(cb).map_or(false, |p| p & !4095 != old), "the store gets a frame of its own");
        t.check(told() == (c + 1, b + 4096), "the new frame of a copied page calls the hook");
        if old != 0 { mm::vmm::unpin_user_page(old); }
        drop(child);
    }
    t_kvmmem_writeback(&mut t, &mut as_, told);

    KVMMEM_AS.store(0, Ordering::Relaxed);
    drop(as_);
    t
}

// ── blkbatch (lane blkbatch) ─────────────────────────────────────────────────
/// `ktest=blkbatch ktest.blkdev=<disk>` (a SCRATCH disk, e.g. nvme1n1 with `nvme.rw=1`): the
/// block-layer write plug against a real queueing device. Merged segmented writes land in LBA
/// order, overlap is ordered, out-of-range is refused, a flush after `finish` and FUA between
/// batches work, and a batch is not slower than the same writes issued serially.
fn t_blkbatch() -> T {
    use drivers::blkdev;
    let mut t = T::new("blkbatch");
    let want = match crate::boot_cmdline().and_then(|c| opt(c, "ktest.blkdev")) { Some(n) => n, None => { t.skip("no ktest.blkdev="); return t; } };
    let mut idx = None;
    for _ in 0..200 { idx = blkdev::lookup_name(want); if idx.is_some() { break; } kthread::msleep(100); }
    let Some(idx) = idx else { t.check(false, &format!("disk {} appears", want)); return t; };
    const B: usize = 4096;
    let tag = |blk: u64, gen: u8| -> u8 { (blk as u8).wrapping_mul(31).wrapping_add(gen) };
    let fill = |blk: u64, gen: u8| -> Vec<u8> { alloc::vec![tag(blk, gen); B] };
    let verify = |t: &mut T, first: u64, n: u64, gen: u8, what: &str| {
        let mut buf = alloc::vec![0u8; B * 64];
        let mut bad = 0u64;
        let mut b = first;
        while b < first + n {
            let c = (first + n - b).min(64);
            if !blkdev::read_blocks(idx, b, &mut buf[..c as usize * B]) { bad += c; b += c; continue; }
            for k in 0..c { if buf[k as usize * B..(k as usize + 1) * B].iter().any(|&x| x != tag(b + k, gen)) { bad += 1; } }
            b += c;
        }
        t.check(bad == 0, &format!("{}: {} bad blocks of {}", what, bad, n));
    };
    // 1. 256 contiguous blocks in a scrambled order merge into few segmented commands.
    let base = 1000u64;
    let bufs: Vec<Vec<u8>> = (0..256u64).map(|i| fill(base + i, 1)).collect();
    let merges0 = blkdev::io_write_merges(idx);
    let mut order: Vec<usize> = (0..256).collect();
    let mut x = 12345u32;
    for i in (1..order.len()).rev() { x = x.wrapping_mul(1664525).wrapping_add(1013904223); order.swap(i, (x >> 8) as usize % (i + 1)); }
    {
        let Some(mut b) = blkdev::Batch::new(idx) else { t.check(false, "Batch::new"); return t; };
        t.check(b.is_queued(), "device queues (VWC=1 NVMe)");
        let mut refused = 0; for &i in &order { if !b.write(base + i as u64, &bufs[i]) { refused += 1; } }
        t.check(refused == 0, "all writes accepted");
        t.check(b.finish().is_ok(), "finish ok (scrambled contiguous)");
    }
    verify(&mut t, base, 256, 1, "scrambled contiguous");
    let merged = blkdev::io_write_merges(idx) - merges0;
    say!("blkbatch: {} merges for 256 scrambled adjacent writes", merged);
    t.check(merged >= 128, "adjacent writes merged");
    // 2. overlap in one batch: the later write wins.
    let (a, c) = (fill(5000, 2), fill(5000, 3));
    {
        let mut b = blkdev::Batch::new(idx).unwrap();
        b.write(5000, &a); b.write(5000, &c);
        t.check(b.finish().is_ok(), "overlap finish ok");
    }
    verify(&mut t, 5000, 1, 3, "overlap later write wins");
    // 3. refused: out of range / bad length; nothing queued.
    {
        let mut b = blkdev::Batch::new(idx).unwrap();
        t.check(!b.write(u64::MAX / 16, &a), "out of range refused");
        t.check(!b.write(5001, &a[..100]), "bad length refused");
        t.check(b.finish().is_ok(), "finish after refusals ok");
    }
    // 4. batch, flush, FUA write, batch: the barrier pattern.
    let (d, e2) = (fill(6000, 4), fill(6002, 4));
    let fu = fill(6001, 4);
    {
        let mut b = blkdev::Batch::new(idx).unwrap();
        b.write(6000, &d);
        t.check(b.finish().is_ok(), "pre-flush batch");
    }
    t.check(blkdev::flush(idx), "flush after finish");
    t.check(blkdev::write_blocks_flags(idx, 6001, &fu, drivers::blockdev::WRITE_PREFLUSH | drivers::blockdev::WRITE_FUA), "PREFLUSH|FUA lone write");
    { let mut b = blkdev::Batch::new(idx).unwrap(); b.write(6002, &e2); t.check(b.finish().is_ok(), "post-FUA batch"); }
    verify(&mut t, 6000, 3, 4, "flush/FUA pattern");
    // 4b. the same as a file-system module has it: as the owner of the fence, which refuses everybody else.
    {
        use crate::kmod::exports as x;
        use kmod_fs::abi::{KBlkDiscard, KBlkReq, KBC_DISCARD, KBC_QUEUES, KBW_FUA, KBW_PREFLUSH};
        let dev = idx as u64;
        let at = |b: u64| b * B as u64;
        let id = x::kapi_blk_fence_own(dev);
        t.check(id > 0, "kapi: fence");
        let bufs: Vec<Vec<u8>> = (0..64u64).map(|i| fill(7000 + i, 6)).collect();
        let mut reqs: Vec<KBlkReq> = bufs.iter().enumerate().map(|(i, b)| KBlkReq { off: at(7000 + i as u64), buf: b.as_ptr(), len: B }).collect();
        let mut bad = usize::MAX;
        t.check(x::kapi_blk_write_batch(dev, reqs.as_ptr(), reqs.len(), id, &mut bad) == 0 && bad == usize::MAX, "kapi: batch");
        verify(&mut t, 7000, 64, 6, "kapi batch");
        t.check(x::kapi_blk_write_batch(dev, reqs.as_ptr(), 1, id + 1, &mut bad) == -30 && bad == 0, "kapi: batch without the fence is EROFS");
        t.check(!blkdev::write_blocks(idx, 7000, &a), "kapi: nobody else writes");
        reqs[5].off = at(u64::MAX / 8192 / 512);
        t.check(x::kapi_blk_write_batch(dev, reqs.as_ptr(), reqs.len(), id, &mut bad) == -22 && bad == 5, "kapi: a write off the device is named");
        let one = fill(7100, 6);
        t.check(x::kapi_blk_write_flags(dev, at(7100), one.as_ptr(), B, KBW_FUA | KBW_PREFLUSH, id) == 0, "kapi: PREFLUSH|FUA");
        t.check(x::kapi_blk_write_flags(dev, at(7100), one.as_ptr(), B, 4, id) == -22, "kapi: unknown flag is EINVAL");
        verify(&mut t, 7100, 1, 6, "kapi FUA");
        let caps = x::kapi_blk_caps(dev);
        t.check(caps & KBC_QUEUES != 0, "kapi: the device queues");
        let mut d = KBlkDiscard::default();
        let info = x::kapi_blk_discard_info(dev, &mut d);
        t.check((info == 0) == (caps & KBC_DISCARD != 0), "kapi: discard is told the same way twice");
        if info == 0 {
            unsafe extern "C" fn no(_: usize, _: u64, _: u64) -> i32 { 0 }
            t.check(d.unit != 0 && d.max >= d.unit, "kapi: discard units");
            t.check(x::kapi_blk_discard(dev, at(7016), at(16), id, Some(no), 0) == -13, "kapi: discard refused by the module");
            verify(&mut t, 7000, 64, 6, "kapi refused discard");
            t.check(x::kapi_blk_discard(dev, at(7016), at(16), id + 1, None, 0) == -30, "kapi: discard without the fence is EROFS");
            t.check(x::kapi_blk_discard(dev, at(7016), at(16), id, None, 0) == 0, "kapi: discard");
            verify(&mut t, 7000, 16, 6, "kapi before the discard");
            verify(&mut t, 7032, 32, 6, "kapi behind the discard");
        } else { say!("blkbatch: no discard on this device"); }
        t.check(x::kapi_blk_fence_release(id) == 0, "kapi: fence gone");
        t.check(x::kapi_blk_write_batch(dev, reqs.as_ptr(), 1, id, core::ptr::null_mut()) == -30, "kapi: nor does the old owner write");
    }
    // 5. speed: 16 MiB of 4 KiB writes, serial vs batch (info + not slower than 0.8x).
    let n = 4096u64;
    let big: Vec<Vec<u8>> = (0..n).map(|i| fill(20000 + i, 5)).collect();
    let t0 = sched::monotonic_ns();
    for i in 0..n { let _ = blkdev::write_blocks(idx, 20000 + i, &big[i as usize]); }
    let t1 = sched::monotonic_ns();
    let ok = {
        let mut b = blkdev::Batch::new(idx).unwrap();
        for i in 0..n { b.write(20000 + i, &big[i as usize]); }
        b.finish().is_ok()
    };
    let t2 = sched::monotonic_ns();
    t.check(ok, "16 MiB batch ok"); // after t2: printing takes time
    verify(&mut t, 20000, n, 5, "16 MiB batch");
    let (ser, bat) = (t1 - t0, t2 - t1);
    say!("blkbatch: 16 MiB as 4 KiB writes: serial {} ms, batch {} ms", ser / 1_000_000, bat / 1_000_000);
    t.check(bat <= ser, "batch not slower than serial");
    t
}

// ── blkfua (lane xfsw2) ──────────────────────────────────────────────────────
/// A memory disk with a volatile write cache, an event log and fault switches: plain writes sit in the
/// cache until `flush`, a crash drops the cache, a FUA write on `native` goes straight to the media.
struct MockCore {
    media: spin::Mutex<Vec<u8>>,
    cache: spin::Mutex<Vec<(usize, Vec<u8>)>>,
    /// (kind: 0 write / 1 flush, fua bit, byte offset, length)
    ev: spin::Mutex<Vec<(u8, bool, u64, usize)>>,
    fail_flush: AtomicBool,
    fail_write: AtomicBool,
}
impl MockCore {
    const SS: usize = 512;
    fn new(sectors: usize) -> MockCore {
        MockCore { media: spin::Mutex::new(alloc::vec![0u8; sectors * Self::SS]), cache: spin::Mutex::new(Vec::new()),
                   ev: spin::Mutex::new(Vec::new()), fail_flush: AtomicBool::new(false), fail_write: AtomicBool::new(false) }
    }
    fn sectors(&self) -> u64 { (self.media.lock().len() / Self::SS) as u64 }
    fn read(&self, lba: u64, buf: &mut [u8]) {
        let o = lba as usize * Self::SS;
        buf.copy_from_slice(&self.media.lock()[o..o + buf.len()]);
        for (co, d) in self.cache.lock().iter() {
            let (a, b) = ((*co).max(o), (*co + d.len()).min(o + buf.len()));
            if a < b { buf[a - o..b - o].copy_from_slice(&d[a - co..b - co]); }
        }
    }
    fn put(&self, lba: u64, buf: &[u8], fua: bool, direct: bool) -> Result<(), drivers::blockdev::BlkErr> {
        if self.fail_write.load(Ordering::SeqCst) { return Err(drivers::blockdev::BlkErr::Io); }
        let o = lba as usize * Self::SS;
        self.ev.lock().push((0, fua, o as u64, buf.len()));
        if direct { self.media.lock()[o..o + buf.len()].copy_from_slice(buf); }
        else { self.cache.lock().push((o, buf.to_vec())); }
        Ok(())
    }
    fn do_flush(&self) -> Result<(), drivers::blockdev::BlkErr> {
        if self.fail_flush.load(Ordering::SeqCst) { return Err(drivers::blockdev::BlkErr::Io); }
        self.ev.lock().push((1, false, 0, 0));
        let mut m = self.media.lock();
        for (co, d) in self.cache.lock().drain(..) { m[co..co + d.len()].copy_from_slice(&d); }
        Ok(())
    }
    /// Power cut: the cache is lost, the media stays.
    fn crash(&self) { self.cache.lock().clear(); }
    fn events(&self) -> Vec<(u8, bool, u64, usize)> { core::mem::take(&mut *self.ev.lock()) }
    fn media_at(&self, lba: u64) -> u8 { self.media.lock()[lba as usize * Self::SS] }
}
/// No native FUA: the trait default (write + flush) applies.
struct MockPlain(MockCore);
/// Native FUA (the NVMe shape): the FUA write bypasses the cache.
struct MockNative(MockCore);
macro_rules! mock_common {
    () => {
        fn sector_size(&self) -> u32 { 512 }
        fn capacity_sectors(&self) -> u64 { self.0.sectors() }
        fn read_sectors(&self, lba: u64, buf: &mut [u8]) -> Result<(), drivers::blockdev::BlkErr> { self.0.read(lba, buf); Ok(()) }
        fn write_sectors(&self, lba: u64, buf: &[u8]) -> Result<(), drivers::blockdev::BlkErr> { self.0.put(lba, buf, false, false) }
        fn flush(&self) -> Result<(), drivers::blockdev::BlkErr> { self.0.do_flush() }
        fn removable(&self) -> bool { false }
        fn name_class(&self) -> &'static str { "vd" }
    };
}
impl drivers::blockdev::BlockDevice for MockPlain { mock_common!(); }
impl drivers::blockdev::BlockDevice for MockNative {
    mock_common!();
    fn supports_fua(&self) -> bool { true }
    fn write_sectors_flags(&self, lba: u64, buf: &[u8], flags: u32) -> Result<(), drivers::blockdev::BlkErr> {
        use drivers::blockdev::{WRITE_FUA, WRITE_PREFLUSH};
        if flags & WRITE_PREFLUSH != 0 { self.0.do_flush()?; }
        self.0.put(lba, buf, flags & WRITE_FUA != 0, flags & WRITE_FUA != 0)
    }
}

/// `ktest=blkreuse`: a disk with two partitions is plugged in and out far more often than either block
/// registry has slots, and freed each time. Every round it gets its nodes, and an index of an earlier round never works again.
fn t_blkreuse() -> T {
    use drivers::blkdev;
    use vfs_server::block;
    const ROUNDS: usize = 400;
    let mut t = T::new("blkreuse");
    let sec = alloc::vec![0x5Au8; 512];
    let mut old: Vec<usize> = Vec::new();
    let (mut names, mut done) = (None, 0);
    for round in 0..ROUNDS {
        let dev = alloc::sync::Arc::new(MockPlain(MockCore::new(128)));
        let seen = alloc::sync::Arc::downgrade(&dev);
        // Every other round a request is still in the device at the unplug: it is freed after that, not before.
        let inside = (round % 2 == 1).then(|| dev.clone());
        let d = match blkdev::register_plugged(dev) {
            Ok(d) => d,
            Err(drivers::blockdev::BlkErr::Unsupported) => { t.skip("no runtime block registry on this build (SD-card facade)"); return t; }
            Err(e) => { t.check(false, &format!("round {}: register: {:?}", round, e)); break; }
        };
        let (Ok(p1), Ok(p2)) = (blkdev::part_add(d, 1, 8 * 512, 16 * 512), blkdev::part_add(d, 2, 32 * 512, 64 * 512)) else {
            t.check(false, &format!("round {}: partitions added", round)); break;
        };
        let paths = blkdev::family_paths(d);
        let first: &Vec<&'static str> = names.get_or_insert_with(|| paths.clone());
        let nodes: Vec<Option<u16>> = paths.iter().map(|p| block::lookup_dev_node(p.as_bytes())).collect();
        let good = [d, p1, p2].iter().all(|i| !old.contains(i))
            && paths.len() == 3 && paths.iter().all(|p| first.contains(p))
            && nodes.iter().all(|n| n.is_some())
            && blkdev::io_stats(p1)[2] == 0
            && blkdev::raw_write(p1, 0, &sec, false) && blkdev::io_stats(p1)[2] == 1
            && blkdev::part_indices(d).len() == 2
            && blkdev::lookup_name(&paths[0][5..]).is_some();
        if !good { t.check(false, &format!("round {}: disk {} parts {} {} paths {:?} nodes {:?} writes {}", round, d, p1, p2, paths, nodes, blkdev::io_stats(p1)[2])); break; }
        // A program that lists the disks just now has the object for a moment too: that goes away, a leak does not.
        let (_, quiet) = blkdev::remove_disk_sync(d, if inside.is_none() { 2000 } else { 0 });
        let t0 = now();
        while seen.strong_count() > inside.is_some() as usize && now() - t0 < 2_000_000_000 { kthread::msleep(1); }
        let kept = quiet == inside.is_none() && seen.strong_count() == inside.is_some() as usize;
        drop(inside);
        if !kept || seen.strong_count() != 0 {
            t.check(false, &format!("round {}: the disk object: quiet {}, {} references left", round, quiet, seen.strong_count())); break;
        }
        // The old indices are dead now and stay so when their slots have new owners.
        for i in [d, p1, p2] { old.push(i); }
        let dead = old.iter().all(|&i| !blkdev::raw_write(i, 0, &sec, false) && blkdev::describe(i).map_or(true, |x| x.gone))
            && blkdev::remove_disk(old[0]) == 0
            && paths.iter().all(|p| block::lookup_dev_node(p.as_bytes()).is_none());
        if !dead { t.check(false, &format!("round {}: an old index or node still works", round)); break; }
        done += 1;
    }
    t.check(done == ROUNDS, &format!("{} of {} plug-ins", done, ROUNDS));
    t
}

/// `ktest=blkfua`: `blkdev::raw_write_flags` and the owned write fence, on memory disks with a volatile
/// cache (event order, crash cut, fault injection) and, with `ktest.blkdev=<name>`, on a real scratch disk.
fn t_blkfua() -> T {
    use drivers::blkdev::{self, RawWriteErr as E};
    use drivers::blockdev::{WRITE_FUA as FUA, WRITE_PREFLUSH as PRE};
    let mut t = T::new("blkfua");
    let plain: &'static MockPlain = alloc::boxed::Box::leak(alloc::boxed::Box::new(MockPlain(MockCore::new(128))));
    let native: &'static MockNative = alloc::boxed::Box::leak(alloc::boxed::Box::new(MockNative(MockCore::new(128))));
    let rp = blkdev::register(plain);
    if matches!(rp, Err(drivers::blockdev::BlkErr::Unsupported)) { t.skip("no runtime block registry on this build (SD-card facade)"); return t; }
    let (Ok(ip), Ok(inat)) = (rp, blkdev::register(native)) else { t.check(false, "mock disks register"); return t; };
    let sec = |b: u8| alloc::vec![b; 512];
    let (w, f) = (0u8, 1u8);
    let kinds = |c: &MockCore| -> Vec<(u8, bool)> { c.events().iter().map(|e| (e.0, e.1)).collect() };
    let c = &plain.0;
    c.events();
    // 1. Flags and event order on a device without native FUA.
    t.check(blkdev::raw_write_flags(ip, 3 * 512, &sec(0x11), 0, None).is_ok(), "plain 512 B write ok");
    t.check(kinds(c) == [(w, false)], "no flags: one write, no flush (negative control for FUA)");
    t.check(blkdev::raw_write_flags(ip, 4 * 512, &sec(0x22), FUA, None).is_ok(), "FUA write ok");
    t.check(kinds(c) == [(w, false), (f, false)], "FUA without native support = write then flush");
    t.check(blkdev::raw_write_flags(ip, 5 * 512, &sec(0x33), PRE, None).is_ok(), "PREFLUSH write ok");
    t.check(kinds(c) == [(f, false), (w, false)], "PREFLUSH = flush then write, no flush after");
    t.check(blkdev::raw_write_flags(ip, 6 * 512, &sec(0x44), PRE | FUA, None).is_ok(), "PREFLUSH|FUA write ok");
    t.check(kinds(c) == [(f, false), (w, false), (f, false)], "PREFLUSH|FUA = flush, write, flush");
    // 2. Crash cut: a FUA write is kept, a plain one is lost (negative control).
    blkdev::raw_write_flags(ip, 10 * 512, &sec(0xA1), FUA, None).unwrap();
    blkdev::raw_write_flags(ip, 11 * 512, &sec(0xB2), 0, None).unwrap();
    c.crash();
    t.check(c.media_at(10) == 0xA1, "crash after FUA write keeps the data");
    t.check(c.media_at(11) == 0, "crash after plain write loses it (negative control)");
    c.events();
    // 3. Granularity: 512 B alone, no read-modify-write, refusals touch nothing.
    for i in 20..25u64 { blkdev::raw_write_flags(ip, i * 512, &sec(0xC0 + i as u8), FUA, None).unwrap(); }
    c.events();
    blkdev::raw_write_flags(ip, 22 * 512, &sec(0xEE), FUA, None).unwrap();
    let ev = c.events();
    t.check(ev.iter().filter(|e| e.0 == 0).count() == 1 && ev[0].2 == 22 * 512 && ev[0].3 == 512, "one 512 B device write, no read-modify-write");
    t.check([20u64, 21, 23, 24].iter().all(|&i| c.media_at(i) == 0xC0 + i as u8) && c.media_at(22) == 0xEE, "neighbouring sectors untouched");
    let b = sec(1);
    t.check(blkdev::raw_write_flags(ip, 100, &b, 0, None) == Err(E::Unaligned), "unaligned offset refused");
    t.check(blkdev::raw_write_flags(ip, 512, &b[..100], 0, None) == Err(E::Unaligned), "sub-sector length refused");
    t.check(blkdev::raw_write_flags(ip, 512, &[], 0, None) == Err(E::Unaligned), "empty write refused");
    t.check(blkdev::raw_write_flags(ip, 128 * 512, &b, 0, None) == Err(E::OutOfRange), "past the end refused");
    t.check(blkdev::raw_write_flags(ip, 512, &b, 0x80, None) == Err(E::BadFlags), "unknown flag refused");
    t.check(c.events().is_empty(), "refused writes reached the device never");
    // 4. Errors come back; a failed pre-flush stops the write; a failed post-flush fails the FUA write.
    c.fail_flush.store(true, Ordering::SeqCst);
    t.check(blkdev::raw_write_flags(ip, 30 * 512, &b, PRE, None) == Err(E::Io(drivers::blockdev::BlkErr::Io)), "failed PREFLUSH is an error");
    t.check(c.events().is_empty(), "failed PREFLUSH: the write was not issued");
    t.check(blkdev::raw_write_flags(ip, 31 * 512, &b, FUA, None).is_err(), "FUA whose emulating flush fails is an error, not Ok");
    t.check(blkdev::raw_write_flags(ip, 32 * 512, &b, 0, None).is_ok(), "same write without FUA does not need the flush (negative control)");
    c.fail_flush.store(false, Ordering::SeqCst);
    c.fail_write.store(true, Ordering::SeqCst);
    t.check(blkdev::raw_write_flags(ip, 33 * 512, &b, FUA, None).is_err(), "failed write is an error");
    c.fail_write.store(false, Ordering::SeqCst);
    c.events();
    // 5. Native FUA: one write with the FUA bit, no flush, and it survives a crash.
    let n = &native.0;
    n.events();
    blkdev::raw_write_flags(inat, 7 * 512, &sec(0x77), FUA, None).unwrap();
    t.check(kinds(n) == [(w, true)], "native FUA: single write with the FUA bit, no flush");
    blkdev::raw_write_flags(inat, 8 * 512, &sec(0x88), 0, None).unwrap();
    n.crash();
    t.check(n.media_at(7) == 0x77 && n.media_at(8) == 0, "native: FUA data survives the cut, plain data does not");
    // 6. Owned fence.
    let tok = blkdev::fence_owned(ip);
    t.check(blkdev::fence_owner_valid(&tok), "token valid while fenced");
    t.check(blkdev::raw_write_flags(ip, 40 * 512, &sec(0x5A), FUA, Some(&tok)).is_ok() && c.media_at(40) == 0x5A, "owner writes its fenced device with FUA");
    t.check(blkdev::raw_write_flags(ip, 41 * 512, &b, FUA, None) == Err(E::Fenced), "another writer through raw_write_flags is refused");
    t.check(!blkdev::raw_write(ip, 41 * 512, &b, false), "raw_write refused as before");
    t.check(!blkdev::write_block(ip, 3, &[0u8; 4096]) && !blkdev::write_blocks(ip, 3, &[0u8; 4096]) && !blkdev::write_blocks_flags(ip, 3, &[0u8; 4096], FUA), "write_block(s)(_flags) refused as before");
    t.check(blkdev::read_only(ip), "entry reports read-only to everyone else");
    t.check(blkdev::raw_write_flags(inat, 41 * 512, &b, 0, Some(&tok)) == Err(E::BadOwner), "token of another device is refused (negative control)");
    t.check(!blkdev::is_fenced(inat), "the other device was never fenced");
    let tok2 = blkdev::fence_owned(ip);
    t.check(blkdev::raw_write_flags(ip, 42 * 512, &b, 0, Some(&tok)) == Err(E::Fenced), "a second fence on the entry shuts the first owner out");
    blkdev::fence_release(&tok2);
    t.check(blkdev::raw_write_flags(ip, 42 * 512, &b, 0, Some(&tok)).is_ok(), "owner writes again once the second fence is gone");
    blkdev::fence_ro(ip);
    t.check(blkdev::raw_write_flags(ip, 43 * 512, &b, 0, Some(&tok)) == Err(E::Fenced), "a plain ro fence next to the owned one refuses the owner too");
    blkdev::unfence(ip); // drops the plain one first, the owned fence stays
    t.check(blkdev::fence_owner_valid(&tok) && blkdev::raw_write_flags(ip, 43 * 512, &b, 0, Some(&tok)).is_ok(), "unfence took the plain reference, the owner's survives");
    // umount: unfence(idx) lifts the owned fence; the token is dead for good.
    blkdev::unfence(ip);
    t.check(!blkdev::fence_owner_valid(&tok), "token invalid after unfence (umount / forced umount / unload)");
    t.check(blkdev::raw_write_flags(ip, 44 * 512, &b, 0, Some(&tok)) == Err(E::BadOwner), "stale token refused");
    let tok3 = blkdev::fence_owned(ip);
    t.check(blkdev::raw_write_flags(ip, 44 * 512, &b, 0, Some(&tok)) == Err(E::BadOwner), "stale token stays dead after a new fence of the same device");
    t.check(blkdev::raw_write_flags(ip, 44 * 512, &b, 0, Some(&tok3)).is_ok(), "the new owner works (negative control)");
    blkdev::fence_release(&tok3);
    blkdev::fence_release(&tok3);
    t.check(blkdev::raw_write_flags(ip, 45 * 512, &b, 0, None).is_ok() && blkdev::raw_write(ip, 46 * 512, &b, false), "unfenced: ordinary writers work again");
    t.check(blkdev::raw_write_flags(ip, 45 * 512, &b, 0, Some(&tok3)) == Err(E::BadOwner), "released token refused");
    // Two fenced partitions of one disk: a whole-disk writer is kept out of both, the smaller one included.
    match (blkdev::part_add(ip, 1, 8 * 512, 16 * 512), blkdev::part_add(ip, 2, 32 * 512, 64 * 512)) {
        (Ok(p1), Ok(p2)) => {
            let (k1, k2) = (blkdev::fence_owned(p1), blkdev::fence_owned(p2));
            c.events();
            let blk = [0u8; 4096];
            t.check(blkdev::raw_write_flags(ip, 8 * 512, &b, 0, None) == Err(E::Fenced) && blkdev::raw_write_flags(ip, 40 * 512, &b, 0, None) == Err(E::Fenced)
                && !blkdev::raw_write(ip, 8 * 512, &b, false), "whole disk: raw writes into either fenced partition refused");
            t.check(!blkdev::write_block(ip, 1, &blk) && !blkdev::write_blocks(ip, 2, &blk) && !blkdev::write_blocks(ip, 5, &blk) && !blkdev::write_blocks_flags(ip, 1, &blk, FUA),
                "whole disk: 4096-block writes into either fenced partition refused");
            t.check(c.events().is_empty(), "whole disk: none of them reached the device");
            t.check(blkdev::write_block(ip, 3, &blk) && blkdev::raw_write_flags(ip, 0, &b, 0, None).is_ok(), "whole disk: the gaps stay writable (negative control)");
            t.check(blkdev::raw_write_flags(p1, 0, &b, 0, Some(&k1)).is_ok() && blkdev::raw_write_flags(p2, 0, &b, 0, Some(&k2)).is_ok()
                && blkdev::raw_write_flags(p1, 0, &b, 0, Some(&k2)) == Err(E::BadOwner), "each partition's owner writes its own partition only");
            blkdev::fence_release(&k1);
            // The mounted root (p1) next to a fenced mounted partition (p2): the VFS busy check must see
            // BOTH ranges of the whole disk, not just the larger one (the fence).
            let old = blkdev::root_override(p1, 16 * 512);
            let hits = |off: u64, len: usize| blkdev::busy_hits(ip, off, len);
            t.check(hits(8 * 512, 512) && hits(23 * 512, 512) && hits(0, 9 * 512), "busy: whole-disk write over the mounted root refused although a bigger fence exists");
            t.check(hits(32 * 512, 512) && hits(95 * 512, 512) && hits(30 * 512, 4 * 512), "busy: whole-disk write over the fenced partition refused");
            t.check(hits(4 * 512, 8 * 512) && hits(20 * 512, 16 * 512), "busy: a write spanning a gap and a busy range refused");
            t.check(!hits(0, 8 * 512) && !hits(24 * 512, 8 * 512) && !hits(96 * 512, 512) && !hits(0, 0), "busy: gaps and unmounted space stay writable (negative control)");
            blkdev::root_override_restore(old);
            t.check(!hits(8 * 512, 512) && hits(40 * 512, 512), "busy: without the root only the fence remains");
            blkdev::fence_release(&k2);
        }
        _ => t.check(false, "mock partitions added"),
    }
    blkdev::remove_disk(ip);
    blkdev::remove_disk(inat);
    // 7. A real scratch disk, when one was given.
    if let Some(want) = crate::boot_cmdline().and_then(|c| opt(c, "ktest.blkdev")) {
        // The scratch disk is exactly 264 MiB (blkfuatest.py); `want=virtio` picks the virtio disk of that size (the
        // boot image and the others are never written).
        let scratch = |i: usize| blkdev::raw_geometry(i).map_or(false, |g| g.1 == 264 << 20);
        let mut idx = None;
        for _ in 0..200 {
            idx = if want == "virtio" { ["vda", "vdb", "vdc", "vdd", "vde", "vdf", "vdg", "vdh"].iter().filter_map(|n| blkdev::lookup_name(n)).find(|&i| scratch(i)) } else { blkdev::lookup_name(want) };
            if idx.is_some() { break; }
            kthread::msleep(100);
        }
        let Some(idx) = idx else { t.check(false, &format!("disk {} appears", want)); return t; };
        if !scratch(idx) || blkdev::describe(idx).map_or(true, |d| d.parent.is_some()) { t.check(false, "ktest.blkdev is a whole 264 MiB scratch disk"); return t; }
        let ss = blkdev::raw_geometry(idx).map_or(512, |g| g.0 as usize);
        let off = 64 * 1024u64;
        let d: Vec<u8> = (0..ss).map(|i| (i as u8) ^ 0x5C).collect();
        t.check(blkdev::raw_write_flags(idx, off, &d, PRE | FUA, None).is_ok(), "real disk: PREFLUSH|FUA sector write ok");
        let mut back = alloc::vec![0u8; ss];
        t.check(blkdev::raw_read(idx, off, &mut back) && back == d, "real disk: data reads back");
        t.check(blkdev::raw_write_flags(idx, off + 1, &d, FUA, None) == Err(E::Unaligned), "real disk: unaligned refused");
        let tk = blkdev::fence_owned(idx);
        let d2 = alloc::vec![0xA7u8; ss];
        t.check(blkdev::raw_write_flags(idx, off, &d2, FUA, Some(&tk)).is_ok(), "real disk: owner writes while fenced");
        t.check(blkdev::raw_write_flags(idx, off, &d, FUA, None) == Err(E::Fenced) && !blkdev::raw_write(idx, off, &d, false), "real disk: others refused");
        t.check(blkdev::raw_read(idx, off, &mut back) && back == d2, "real disk: the refused write changed nothing");
        blkdev::unfence(idx);
        t.check(blkdev::raw_write_flags(idx, off, &d, FUA, Some(&tk)) == Err(E::BadOwner), "real disk: token dead after unfence");
        t.check(blkdev::raw_write(idx, off, &d, false) && blkdev::raw_read(idx, off, &mut back) && back == d, "real disk: unfenced write works");
    }
    t
}
