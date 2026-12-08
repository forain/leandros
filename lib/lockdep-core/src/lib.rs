//! lockdep-lite checker core (irqsys lane I2, design §5).
//!
//! Pure logic: a fixed open-addressed class table, per-class IRQ-usage flags,
//! a per-CPU held stack, a lock-order edge table and a per-CPU `irq_save`
//! stack. Everything is relaxed atomics, so one static instance is usable
//! from task and IRQ context with no lock of its own (a checker lock would
//! deadlock against the IRQ it is checking). Races between CPUs can only
//! lose or duplicate a report, never corrupt a table.
//!
//! The kernel glue (hooks, context queries, logging, `/proc/lockdep`) lives
//! in `sched/src/lockdep.rs`; this crate knows nothing about it. A "site" is an
//! opaque `usize` (the kernel passes a `&'static Location` pointer).
#![cfg_attr(not(test), no_std)]

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

pub const NCLASS: usize = 8192;
pub const NEDGE: usize = 4096;
pub const MAX_CPUS: usize = 64;
pub const HELD_DEPTH: usize = 16;
pub const IRQ_NEST_MAX: usize = 8;
pub const SAVE_DEPTH: usize = 8;
pub const NREPORT: usize = 64;

/// Lock kinds.
pub const IRQSAFE: u32 = 0;
pub const PLAIN: u32 = 1;
pub const HANDROLLED: u32 = 2;
pub const SLEEPSLOT: u32 = 3;

/// Class usage flags.
pub const F_IN_IRQ: u32 = 1;
pub const F_HELD_IRQ_ON: u32 = 2;
pub const F_ACROSS_WINDOW: u32 = 4;

/// Rules (design §5 numbering; 8 = non-nested `irq_restore`).
pub const R_IRQ_TAKES_PLAIN: u32 = 1;
pub const R_IRQ_ON_VS_IN_IRQ: u32 = 2;
pub const R_ACROSS_WINDOW: u32 = 3;
pub const R_LEAK: u32 = 4;
pub const R_ORDER: u32 = 6;
pub const R_NMI: u32 = 7;
pub const R_NONNESTED: u32 = 8;

pub fn rule_text(rule: u32) -> &'static str {
    match rule {
        R_IRQ_TAKES_PLAIN => "IRQ takes non-irqsave lock",
        R_IRQ_ON_VS_IN_IRQ => "{IN-HARDIRQ} vs {HARDIRQ-ON} (taken in IRQ and held with IRQs on)",
        R_ACROSS_WINDOW => "IRQ-taken lock held across an IRQ window",
        R_LEAK => "lock/irq-depth leak at exit",
        R_ORDER => "lock order inversion (ABBA)",
        R_NMI => "blocking lock or call_once in NMI/#MC",
        R_NONNESTED => "non-nested irq_restore",
        _ => "?",
    }
}

pub fn kind_text(kind: u32) -> &'static str {
    match kind { IRQSAFE => "irqsafe", PLAIN => "plain", HANDROLLED => "handrolled", SLEEPSLOT => "sleepslot", _ => "?" }
}

/// Context of an acquire, supplied by the glue.
#[derive(Clone, Copy, Default)]
pub struct Ctx {
    pub in_irq: bool,
    pub irq_on: bool,
    pub in_nmi: bool,
}

/// One finding. `key` is the class address (0 for rule 8); `site_a`/`site_b`
/// are the two code sites involved (0 = none).
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Report {
    pub rule: u32,
    pub key: usize,
    pub kind: u32,
    pub site_a: usize,
    pub site_b: usize,
}

/// A task's pending `irq_save` stack, carried across a context switch.
#[derive(Clone, Copy, Default)]
pub struct SaveSnap {
    pub n: u32,
    pub flags: [usize; SAVE_DEPTH],
    pub sites: [usize; SAVE_DEPTH],
}

/// Findings produced by one call (at most 4 are possible).
#[derive(Default)]
pub struct Out {
    pub n: usize,
    pub r: [Report; 4],
}

impl Out {
    pub const fn new() -> Self { Out { n: 0, r: [Report { rule: 0, key: 0, kind: 0, site_a: 0, site_b: 0 }; 4] } }
    fn push(&mut self, r: Report) { if self.n < 4 { self.r[self.n] = r; self.n += 1; } }
    pub fn rules(&self) -> impl Iterator<Item = u32> + '_ { self.r[..self.n].iter().map(|r| r.rule) }
    pub fn has(&self, rule: u32) -> bool { self.rules().any(|x| x == rule) }
}

struct Class {
    key: AtomicUsize,
    kind: AtomicU32,
    flags: AtomicU32,
    /// Bit per rule already reported for this class (log once).
    rep: AtomicU32,
    site: AtomicUsize,
    site_irq: AtomicUsize,
    site_on: AtomicUsize,
    site_win: AtomicUsize,
}

impl Class {
    const fn new() -> Self {
        Class {
            key: AtomicUsize::new(0), kind: AtomicU32::new(0), flags: AtomicU32::new(0), rep: AtomicU32::new(0),
            site: AtomicUsize::new(0), site_irq: AtomicUsize::new(0), site_on: AtomicUsize::new(0),
            site_win: AtomicUsize::new(0),
        }
    }
}

struct PerCpu {
    /// Class index + 1 per held entry.
    held: [AtomicU32; HELD_DEPTH],
    n: AtomicU32,
    /// Held depth at each nested IRQ entry.
    irq_mark: [AtomicU32; IRQ_NEST_MAX],
    irq_n: AtomicU32,
    saves: [AtomicUsize; SAVE_DEPTH],
    save_sites: [AtomicUsize; SAVE_DEPTH],
    save_n: AtomicU32,
}

impl PerCpu {
    const fn new() -> Self {
        PerCpu {
            held: [const { AtomicU32::new(0) }; HELD_DEPTH], n: AtomicU32::new(0),
            irq_mark: [const { AtomicU32::new(0) }; IRQ_NEST_MAX], irq_n: AtomicU32::new(0),
            saves: [const { AtomicUsize::new(0) }; SAVE_DEPTH], save_sites: [const { AtomicUsize::new(0) }; SAVE_DEPTH], save_n: AtomicU32::new(0),
        }
    }
}

pub struct Core {
    classes: [Class; NCLASS],
    /// `((from + 1) << 32) | (to + 1)`, 0 = empty.
    edges: [core::sync::atomic::AtomicU64; NEDGE],
    cpus: [PerCpu; MAX_CPUS],
    reports: [[AtomicUsize; 5]; NREPORT],
    nreports: AtomicU32,
    overflow: AtomicU32,
    edge_full: AtomicU32,
    stack_overflow: AtomicU32,
    nclasses: AtomicU32,
    nedges: AtomicU32,
    nonnested: AtomicU32,
    /// Sites already reported for rule 8 (small open table).
    seen8: [AtomicUsize; 64],
}

#[inline]
fn hash(key: usize) -> usize {
    ((key >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as usize)) >> 7
}

impl Core {
    pub const fn new() -> Self {
        Core {
            classes: [const { Class::new() }; NCLASS],
            edges: [const { core::sync::atomic::AtomicU64::new(0) }; NEDGE],
            cpus: [const { PerCpu::new() }; MAX_CPUS],
            reports: [const { [const { AtomicUsize::new(0) }; 5] }; NREPORT],
            nreports: AtomicU32::new(0),
            overflow: AtomicU32::new(0),
            edge_full: AtomicU32::new(0),
            stack_overflow: AtomicU32::new(0),
            nclasses: AtomicU32::new(0),
            nedges: AtomicU32::new(0),
            nonnested: AtomicU32::new(0),
            seen8: [const { AtomicUsize::new(0) }; 64],
        }
    }

    fn cpu(&self, c: usize) -> &PerCpu { &self.cpus[c.min(MAX_CPUS - 1)] }

    /// Find or create the class of `key`. `None` on table overflow (counted).
    fn class(&self, key: usize, kind: u32, site: usize) -> Option<usize> {
        let mut i = hash(key) % NCLASS;
        for _ in 0..NCLASS {
            let c = &self.classes[i];
            let k = c.key.load(Relaxed);
            if k == key { return Some(i); }
            if k == 0 {
                if c.key.compare_exchange(0, key, Relaxed, Relaxed).is_ok() {
                    c.kind.store(kind, Relaxed);
                    c.site.store(site, Relaxed);
                    self.nclasses.fetch_add(1, Relaxed);
                    return Some(i);
                }
                if c.key.load(Relaxed) == key { return Some(i); }
            }
            i = (i + 1) % NCLASS;
        }
        self.overflow.fetch_add(1, Relaxed);
        None
    }

    fn record(&self, r: &Report) {
        let i = self.nreports.fetch_add(1, Relaxed) as usize % NREPORT;
        let s = &self.reports[i];
        s[0].store(r.rule as usize, Relaxed);
        s[1].store(r.key, Relaxed);
        s[2].store(r.kind as usize, Relaxed);
        s[3].store(r.site_a, Relaxed);
        s[4].store(r.site_b, Relaxed);
    }

    /// Report `rule` against class `ci` once.
    fn emit(&self, out: &mut Out, ci: usize, rule: u32, site_a: usize, site_b: usize) {
        let c = &self.classes[ci];
        let bit = 1u32 << rule;
        if c.rep.fetch_or(bit, Relaxed) & bit != 0 { return; }
        let r = Report { rule, key: c.key.load(Relaxed), kind: c.kind.load(Relaxed), site_a, site_b };
        self.record(&r);
        out.push(r);
    }

    fn push(&self, cpu: &PerCpu, ci: usize) {
        let n = cpu.n.load(Relaxed) as usize;
        if n >= HELD_DEPTH { self.stack_overflow.fetch_add(1, Relaxed); return; }
        cpu.held[n].store(ci as u32 + 1, Relaxed);
        cpu.n.store(n as u32 + 1, Relaxed);
    }

    fn set_flag(&self, ci: usize, flag: u32, site: usize) -> u32 {
        let c = &self.classes[ci];
        let old = c.flags.fetch_or(flag, Relaxed);
        if old & flag == 0 {
            match flag {
                F_IN_IRQ => c.site_irq.store(site, Relaxed),
                F_HELD_IRQ_ON => c.site_on.store(site, Relaxed),
                _ => c.site_win.store(site, Relaxed),
            }
        }
        old
    }

    /// An acquire of lock `key` (kind `kind`) at `site` on `cpu`.
    /// `blocking`: a lock() that may spin; false for a successful try-lock
    /// (recorded as held, no order or blocking-context checks).
    pub fn acquire(&self, cpu: usize, key: usize, kind: u32, site: usize, ctx: Ctx, blocking: bool, out: &mut Out) {
        let Some(ci) = self.class(key, kind, site) else { return };
        let c = &self.classes[ci];
        let pc = self.cpu(cpu);

        if ctx.in_nmi && blocking {
            self.emit(out, ci, R_NMI, site, 0);
        }
        if ctx.in_irq {
            if (blocking && kind != IRQSAFE) || kind == SLEEPSLOT {
                self.emit(out, ci, R_IRQ_TAKES_PLAIN, site, 0);
            }
            // A try-lock in IRQ context never spins: when the interrupted
            // task holds the lock the IRQ just backs off (console, GPU ISR),
            // so it does not make the class IRQ-used.
            if blocking { self.set_flag(ci, F_IN_IRQ, site); }
            let f = c.flags.load(Relaxed);
            if blocking && f & F_HELD_IRQ_ON != 0 {
                self.emit(out, ci, R_IRQ_ON_VS_IN_IRQ, c.site_on.load(Relaxed), site);
            }
            if f & F_ACROSS_WINDOW != 0 && blocking {
                self.emit(out, ci, R_ACROSS_WINDOW, c.site_win.load(Relaxed), site);
            }
        } else if ctx.irq_on && kind != IRQSAFE {
            self.set_flag(ci, F_HELD_IRQ_ON, site);
            if c.flags.load(Relaxed) & F_IN_IRQ != 0 {
                self.emit(out, ci, R_IRQ_ON_VS_IN_IRQ, c.site_irq.load(Relaxed), site);
            }
        }

        // Lock order: previous held class -> this one.
        if blocking {
            let n = pc.n.load(Relaxed) as usize;
            if n > 0 {
                let p = pc.held[n - 1].load(Relaxed) as usize;
                if p != 0 && p - 1 != ci {
                    self.edge(p - 1, ci, out);
                }
            }
        }
        self.push(pc, ci);
    }

    fn edge(&self, a: usize, b: usize, out: &mut Out) {
        let fwd = ((a as u64 + 1) << 32) | (b as u64 + 1);
        let rev = ((b as u64 + 1) << 32) | (a as u64 + 1);
        let mut i = (hash(fwd as usize) ^ hash(fwd as usize >> 17)) % NEDGE;
        let mut found_fwd = false;
        let mut slot = None;
        for _ in 0..NEDGE {
            let v = self.edges[i].load(Relaxed);
            if v == fwd { found_fwd = true; break; }
            if v == 0 { slot = Some(i); break; }
            i = (i + 1) % NEDGE;
        }
        if !found_fwd {
            match slot {
                Some(s) => {
                    if self.edges[s].compare_exchange(0, fwd, Relaxed, Relaxed).is_ok() { self.nedges.fetch_add(1, Relaxed); }
                }
                None => { self.edge_full.fetch_add(1, Relaxed); }
            }
        }
        // Reverse edge present and either class is IRQ-used: ABBA.
        if self.has_edge(rev) {
            let (ca, cb) = (&self.classes[a], &self.classes[b]);
            if (ca.flags.load(Relaxed) | cb.flags.load(Relaxed)) & F_IN_IRQ != 0 {
                self.emit(out, b, R_ORDER, ca.site.load(Relaxed), cb.site.load(Relaxed));
            }
        }
    }

    fn has_edge(&self, e: u64) -> bool {
        let mut i = (hash(e as usize) ^ hash(e as usize >> 17)) % NEDGE;
        for _ in 0..NEDGE {
            let v = self.edges[i].load(Relaxed);
            if v == e { return true; }
            if v == 0 { return false; }
            i = (i + 1) % NEDGE;
        }
        false
    }

    /// Release of lock `key` on `cpu`. Unknown or already-popped locks are
    /// ignored (acquired before the checker was on, or migrated).
    pub fn release(&self, cpu: usize, key: usize) {
        let Some(ci) = self.find(key) else { return };
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed) as usize;
        let mut i = n;
        while i > 0 {
            if pc.held[i - 1].load(Relaxed) as usize == ci + 1 {
                // Remove entry i-1, keeping order.
                for j in i..n { let v = pc.held[j].load(Relaxed); pc.held[j - 1].store(v, Relaxed); }
                pc.n.store(n as u32 - 1, Relaxed);
                return;
            }
            i -= 1;
        }
    }

    fn find(&self, key: usize) -> Option<usize> {
        let mut i = hash(key) % NCLASS;
        for _ in 0..NCLASS {
            let k = self.classes[i].key.load(Relaxed);
            if k == key { return Some(i); }
            if k == 0 { return None; }
            i = (i + 1) % NCLASS;
        }
        None
    }

    /// A slot acquire that requires the caller to hold nothing (`QUIESCE_TGID`):
    /// any held lock is a finding against the slot's class.
    pub fn assert_clear(&self, cpu: usize, key: usize, kind: u32, site: usize, out: &mut Out) {
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed) as usize;
        if n == 0 { return; }
        let Some(ci) = self.class(key, kind, site) else { return };
        let top = pc.held[n - 1].load(Relaxed) as usize;
        let held_site = if top != 0 { self.classes[top - 1].site.load(Relaxed) } else { 0 };
        self.emit(out, ci, R_LEAK, site, held_site);
    }

    /// An IRQ window (`irq_window`, `irq_halt_until`, an IRQ-open spin) opens
    /// on `cpu`: every held class is held across it.
    pub fn window(&self, cpu: usize, site: usize, out: &mut Out) {
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed) as usize;
        for i in 0..n {
            let ci = pc.held[i].load(Relaxed) as usize;
            if ci == 0 { continue; }
            let ci = ci - 1;
            self.set_flag(ci, F_ACROSS_WINDOW, site);
            let c = &self.classes[ci];
            if c.flags.load(Relaxed) & F_IN_IRQ != 0 {
                self.emit(out, ci, R_ACROSS_WINDOW, site, c.site_irq.load(Relaxed));
            }
        }
    }

    /// Hard-IRQ entry on `cpu`: remember the held depth.
    pub fn irq_enter(&self, cpu: usize) {
        let pc = self.cpu(cpu);
        let k = pc.irq_n.load(Relaxed) as usize;
        if k < IRQ_NEST_MAX { pc.irq_mark[k].store(pc.n.load(Relaxed), Relaxed); }
        pc.irq_n.store(k as u32 + 1, Relaxed);
    }

    /// Hard-IRQ exit: the handler must have released everything it took.
    pub fn irq_exit(&self, cpu: usize, site: usize, out: &mut Out) {
        let pc = self.cpu(cpu);
        let k = pc.irq_n.load(Relaxed) as usize;
        if k == 0 { return; }
        pc.irq_n.store(k as u32 - 1, Relaxed);
        if k > IRQ_NEST_MAX { return; }
        let mark = pc.irq_mark[k - 1].load(Relaxed);
        let n = pc.n.load(Relaxed);
        if n > mark {
            let top = pc.held[n as usize - 1].load(Relaxed) as usize;
            if top != 0 { self.emit(out, top - 1, R_LEAK, site, 0); }
            pc.n.store(mark, Relaxed); // truncate: avoid cascades
        }
    }

    /// Syscall exit: nothing may be held and the IRQ state must match the
    /// frame's (`frame_irq_on` is what the frame will restore).
    pub fn check_exit(&self, cpu: usize, site: usize, frame_irq_on: bool, irq_on: bool, out: &mut Out) {
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed);
        if n != 0 {
            let top = pc.held[n as usize - 1].load(Relaxed) as usize;
            if top != 0 { self.emit(out, top - 1, R_LEAK, site, 0); }
            pc.n.store(0, Relaxed);
        }
        let sn = pc.save_n.load(Relaxed);
        if sn != 0 || frame_irq_on != irq_on {
            // Name the innermost pending `irq_save` (the unmatched one).
            let pend = if sn != 0 && (sn as usize) <= SAVE_DEPTH { pc.save_sites[sn as usize - 1].load(Relaxed) } else { 0 };
            pc.save_n.store(0, Relaxed);
            self.report8(site, pend, out);
        }
    }

    fn report8(&self, site: usize, site_b: usize, out: &mut Out) {
        self.nonnested.fetch_add(1, Relaxed);
        let sig = (site ^ site_b.wrapping_mul(0x9E37_79B1)) | 1;
        let mut i = hash(sig) % 64;
        for _ in 0..64 {
            let v = self.seen8[i].load(Relaxed);
            if v == sig { return; }
            if v == 0 {
                if self.seen8[i].compare_exchange(0, sig, Relaxed, Relaxed).is_ok() { break; }
                continue;
            }
            i = (i + 1) % 64;
        }
        let r = Report { rule: R_NONNESTED, key: 0, kind: 0, site_a: site, site_b };
        self.record(&r);
        out.push(r);
    }

    /// `irq_save` returned `flags` at `site`.
    pub fn irq_save(&self, cpu: usize, flags: usize, site: usize) {
        let pc = self.cpu(cpu);
        let n = pc.save_n.load(Relaxed) as usize;
        if n < SAVE_DEPTH { pc.saves[n].store(flags, Relaxed); pc.save_sites[n].store(site, Relaxed); }
        pc.save_n.store(n as u32 + 1, Relaxed);
    }

    /// The task on `cpu` switches away: its pending `irq_save`s (kernel sleeps
    /// keep IRQs masked across the switch) leave this CPU's stack with it.
    pub fn saves_take(&self, cpu: usize) -> SaveSnap {
        let pc = self.cpu(cpu);
        let n = (pc.save_n.load(Relaxed) as usize).min(SAVE_DEPTH);
        let mut s = SaveSnap { n: n as u32, ..SaveSnap::default() };
        for i in 0..n { s.flags[i] = pc.saves[i].load(Relaxed); s.sites[i] = pc.save_sites[i].load(Relaxed); }
        pc.save_n.store(0, Relaxed);
        s
    }

    /// The task resumes on `cpu` (maybe another one): its saves come back.
    pub fn saves_put(&self, cpu: usize, s: &SaveSnap) {
        let pc = self.cpu(cpu);
        let base = pc.save_n.load(Relaxed) as usize;
        for i in 0..s.n as usize {
            if base + i < SAVE_DEPTH { pc.saves[base + i].store(s.flags[i], Relaxed); pc.save_sites[base + i].store(s.sites[i], Relaxed); }
        }
        pc.save_n.store((base + s.n as usize) as u32, Relaxed);
    }

    /// The innermost pending save belongs to a task that is about to sleep
    /// with IRQs still masked (the park sequence of the sleeping locks): its
    /// restore will run on whatever CPU wakes it, so take it off this CPU's
    /// stack (re-push it there with [`Self::irq_save`] before the restore).
    pub fn irq_forget(&self, cpu: usize) {
        let pc = self.cpu(cpu);
        let n = pc.save_n.load(Relaxed);
        if n > 0 { pc.save_n.store(n - 1, Relaxed); }
    }

    /// `irq_restore(flags)` at `site`: must restore the innermost save.
    pub fn irq_restore(&self, cpu: usize, flags: usize, site: usize, out: &mut Out) {
        let pc = self.cpu(cpu);
        let n = pc.save_n.load(Relaxed) as usize;
        // Empty: its save predates the checker (or ran on another CPU); not a finding.
        if n == 0 { return; }
        if n > SAVE_DEPTH { pc.save_n.store(n as u32 - 1, Relaxed); return; }
        if pc.saves[n - 1].load(Relaxed) == flags {
            pc.save_n.store(n as u32 - 1, Relaxed);
            return;
        }
        // Out of order: drop the matching entry if any, and report against the
        // innermost save (the one that should have been restored first).
        let inner = pc.save_sites[n - 1].load(Relaxed);
        let mut i = n;
        while i > 0 {
            if pc.saves[i - 1].load(Relaxed) == flags {
                for j in i..n {
                    pc.saves[j - 1].store(pc.saves[j].load(Relaxed), Relaxed);
                    pc.save_sites[j - 1].store(pc.save_sites[j].load(Relaxed), Relaxed);
                }
                pc.save_n.store(n as u32 - 1, Relaxed);
                break;
            }
            i -= 1;
        }
        self.report8(site, inner, out);
    }

    /// `Once::call_once` (or any NMI-forbidden operation) in `ctx`.
    pub fn call_once(&self, key: usize, site: usize, ctx: Ctx, out: &mut Out) {
        if !(ctx.in_irq || ctx.in_nmi) { return; }
        if let Some(ci) = self.class(key, PLAIN, site) { self.emit(out, ci, R_NMI, site, 0); }
    }

    // ── introspection (/proc/lockdep, tests) ─────────────────────────────

    pub fn nclasses(&self) -> u32 { self.nclasses.load(Relaxed) }
    pub fn nedges(&self) -> u32 { self.nedges.load(Relaxed) }
    pub fn overflow(&self) -> u32 { self.overflow.load(Relaxed) }
    pub fn edge_full(&self) -> u32 { self.edge_full.load(Relaxed) }
    pub fn stack_overflow(&self) -> u32 { self.stack_overflow.load(Relaxed) }
    pub fn nonnested(&self) -> u32 { self.nonnested.load(Relaxed) }
    pub fn nreports(&self) -> u32 { self.nreports.load(Relaxed) }
    pub fn held_depth(&self, cpu: usize) -> u32 { self.cpu(cpu).n.load(Relaxed) }
    #[doc(hidden)]
    pub fn save_n_reset_for_test(&self, cpu: usize) { self.cpu(cpu).save_n.store(0, Relaxed); }
    pub fn save_depth(&self, cpu: usize) -> u32 { self.cpu(cpu).save_n.load(Relaxed) }

    /// Class `i` (table slot): `(key, kind, flags, site)`, `None` if empty.
    pub fn class_at(&self, i: usize) -> Option<(usize, u32, u32, usize)> {
        let c = self.classes.get(i)?;
        let k = c.key.load(Relaxed);
        if k == 0 { return None; }
        Some((k, c.kind.load(Relaxed), c.flags.load(Relaxed), c.site.load(Relaxed)))
    }

    /// Recorded report `i` (oldest first while fewer than `NREPORT`).
    pub fn report_at(&self, i: usize) -> Option<Report> {
        if i >= (self.nreports.load(Relaxed) as usize).min(NREPORT) { return None; }
        let s = &self.reports[i];
        Some(Report { rule: s[0].load(Relaxed) as u32, key: s[1].load(Relaxed), kind: s[2].load(Relaxed) as u32,
                      site_a: s[3].load(Relaxed), site_b: s[4].load(Relaxed) })
    }

    /// Edge `i` (table slot) as `(from_key, to_key)`.
    pub fn edge_at(&self, i: usize) -> Option<(usize, usize)> {
        let v = self.edges.get(i)?.load(Relaxed);
        if v == 0 { return None; }
        let (a, b) = ((v >> 32) as usize - 1, (v & 0xffff_ffff) as usize - 1);
        Some((self.classes[a].key.load(Relaxed), self.classes[b].key.load(Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core() -> Box<Core> {
        // Core is large (it lives in .bss in the kernel); build it on the heap.
        let b: Box<core::mem::MaybeUninit<Core>> = unsafe {
            let layout = std::alloc::Layout::new::<Core>();
            Box::from_raw(std::alloc::alloc_zeroed(layout) as *mut core::mem::MaybeUninit<Core>)
        };
        // All-zero is the valid initial state of every field.
        unsafe { Box::from_raw(Box::into_raw(b) as *mut Core) }
    }

    const TASK_ON: Ctx = Ctx { in_irq: false, irq_on: true, in_nmi: false };
    const TASK_OFF: Ctx = Ctx { in_irq: false, irq_on: false, in_nmi: false };
    const IRQ: Ctx = Ctx { in_irq: true, irq_on: false, in_nmi: false };
    const NMI: Ctx = Ctx { in_irq: false, irq_on: false, in_nmi: true };

    fn acq(c: &Core, cpu: usize, key: usize, kind: u32, site: usize, ctx: Ctx, blocking: bool) -> Out {
        let mut o = Out::new();
        c.acquire(cpu, key, kind, site, ctx, blocking, &mut o);
        o
    }

    #[test]
    fn rule1_irq_takes_plain() {
        let c = core();
        let o = acq(&c, 0, 0x1000, PLAIN, 1, IRQ, true);
        assert!(o.has(R_IRQ_TAKES_PLAIN));
        // Reported once per class.
        c.release(0, 0x1000);
        assert!(!acq(&c, 0, 0x1000, PLAIN, 1, IRQ, true).has(R_IRQ_TAKES_PLAIN));
    }

    #[test]
    fn rule1_silent_for_irqsafe_and_try() {
        let c = core();
        assert_eq!(acq(&c, 0, 0x1000, IRQSAFE, 1, IRQ, true).n, 0);
        assert_eq!(acq(&c, 0, 0x2000, PLAIN, 2, IRQ, false).n, 0);
        // A sleep slot is forbidden in IRQ even via try.
        assert!(acq(&c, 0, 0x3000, SLEEPSLOT, 3, IRQ, false).has(R_IRQ_TAKES_PLAIN));
    }

    #[test]
    fn try_in_irq_does_not_make_class_irq_used() {
        let c = core();
        // The IRQ only try-locks (console / GPU ISR back off): a task holding
        // the class with IRQs on, before or after, is not a finding.
        let _ = acq(&c, 0, 0x4800, PLAIN, 10, IRQ, false);
        c.release(0, 0x4800);
        assert_eq!(acq(&c, 1, 0x4800, PLAIN, 11, TASK_ON, true).n, 0);
        c.release(1, 0x4800);
        assert_eq!(acq(&c, 0, 0x4800, PLAIN, 12, IRQ, false).n, 0);
        c.release(0, 0x4800);
        // ... and holding it across an IRQ window is fine for the same reason.
        let _ = acq(&c, 1, 0x4800, PLAIN, 13, TASK_ON, true);
        let mut o = Out::new();
        c.window(1, 14, &mut o);
        assert_eq!(o.n, 0);
    }

    #[test]
    fn switch_carries_saves_across_cpus() {
        let c = core();
        c.irq_save(0, 0x2, 100);
        c.irq_save(0, 0x2, 101);
        let snap = c.saves_take(0);
        assert_eq!((snap.n, c.save_depth(0)), (2, 0));
        // The sleeper's CPU runs another task meanwhile, balanced.
        c.irq_save(0, 0x0, 200);
        let mut o = Out::new();
        c.irq_restore(0, 0x0, 201, &mut o);
        assert_eq!(o.n, 0);
        c.saves_put(1, &snap);
        assert_eq!(c.save_depth(1), 2);
        c.irq_restore(1, 0x2, 102, &mut o);
        c.irq_restore(1, 0x2, 103, &mut o);
        assert_eq!((o.n, c.save_depth(1), c.nonnested()), (0, 0, 0));
    }

    #[test]
    fn park_moves_the_pending_save_between_cpus() {
        let c = core();
        // Task: irq_save on cpu 0, sleeps (park), wakes on cpu 1, restores.
        c.irq_save(0, 0x2, 100);
        c.irq_forget(0);
        assert_eq!(c.save_depth(0), 0);
        c.irq_save(1, 0x2, 101); // re-registered by the unpark hook
        let mut o = Out::new();
        c.irq_restore(1, 0x2, 102, &mut o);
        assert_eq!(o.n, 0);
        assert_eq!(c.save_depth(1), 0);
        assert_eq!(c.nonnested(), 0);
    }

    #[test]
    fn rule2_irq_then_task_with_irqs_on() {
        let c = core();
        // Handler path takes it (irqsafe so rule 1 is quiet), task takes with IRQs on.
        let _ = acq(&c, 0, 0x4000, PLAIN, 10, IRQ, true);
        c.release(0, 0x4000);
        let o = acq(&c, 1, 0x4000, PLAIN, 11, TASK_ON, true);
        assert!(o.has(R_IRQ_ON_VS_IN_IRQ));
        let r = o.r[0];
        assert_eq!((r.site_a, r.site_b), (10, 11));
    }

    #[test]
    fn rule2_task_on_then_irq() {
        let c = core();
        let _ = acq(&c, 0, 0x5000, PLAIN, 20, TASK_ON, true);
        c.release(0, 0x5000);
        let o = acq(&c, 1, 0x5000, PLAIN, 21, IRQ, true);
        assert!(o.has(R_IRQ_ON_VS_IN_IRQ));
    }

    #[test]
    fn rule2_correct_variant_silent() {
        let c = core();
        // IRQ takes it; task side always takes it with IRQs masked.
        assert_eq!(acq(&c, 0, 0x6000, IRQSAFE, 30, IRQ, true).n, 0);
        c.release(0, 0x6000);
        assert_eq!(acq(&c, 0, 0x6000, IRQSAFE, 31, TASK_OFF, true).n, 0);
        // Plain lock, never used in IRQ, held with IRQs on: fine.
        assert_eq!(acq(&c, 0, 0x7000, PLAIN, 32, TASK_ON, true).n, 0);
    }

    #[test]
    fn rule3_window() {
        let c = core();
        let _ = acq(&c, 0, 0x8000, IRQSAFE, 40, IRQ, true); // IN_IRQ
        c.release(0, 0x8000);
        let _ = acq(&c, 0, 0x8000, IRQSAFE, 41, TASK_OFF, true);
        let mut o = Out::new();
        c.window(0, 42, &mut o);
        assert!(o.has(R_ACROSS_WINDOW));
        // No-IRQ-class held across a window: silent.
        c.release(0, 0x8000);
        let _ = acq(&c, 0, 0x8100, PLAIN, 43, TASK_OFF, true);
        let mut o = Out::new();
        c.window(0, 44, &mut o);
        assert_eq!(o.n, 0);
        // But a later IRQ use of the window-held class reports.
        c.release(0, 0x8100);
        assert!(acq(&c, 1, 0x8100, IRQSAFE, 45, IRQ, true).has(R_ACROSS_WINDOW));
    }

    #[test]
    fn rule4_irq_exit_leak() {
        let c = core();
        c.irq_enter(0);
        let _ = acq(&c, 0, 0x9000, IRQSAFE, 50, IRQ, true);
        let mut o = Out::new();
        c.irq_exit(0, 51, &mut o);
        assert!(o.has(R_LEAK));
        assert_eq!(c.held_depth(0), 0);
        // Balanced handler is silent.
        c.irq_enter(0);
        let _ = acq(&c, 0, 0x9100, IRQSAFE, 52, IRQ, true);
        c.release(0, 0x9100);
        let mut o = Out::new();
        c.irq_exit(0, 53, &mut o);
        assert_eq!(o.n, 0);
    }

    #[test]
    fn rule4_syscall_exit() {
        let c = core();
        let _ = acq(&c, 2, 0xa000, PLAIN, 60, TASK_OFF, true);
        let mut o = Out::new();
        c.check_exit(2, 61, true, true, &mut o);
        assert!(o.has(R_LEAK));
        let mut o = Out::new();
        c.check_exit(2, 62, true, true, &mut o);
        assert_eq!(o.n, 0);
        // IF state mismatch.
        let mut o = Out::new();
        c.check_exit(2, 63, true, false, &mut o);
        assert!(o.has(R_NONNESTED));
    }

    #[test]
    fn rule6_abba_irq_class() {
        let c = core();
        // Handler: A then B (A is IRQ-used).
        let _ = acq(&c, 0, 0xb000, IRQSAFE, 70, IRQ, true);
        let _ = acq(&c, 0, 0xb100, IRQSAFE, 71, IRQ, true);
        c.release(0, 0xb100);
        c.release(0, 0xb000);
        // Task: B then A -> inversion.
        let _ = acq(&c, 1, 0xb100, IRQSAFE, 72, TASK_OFF, true);
        let o = acq(&c, 1, 0xb000, IRQSAFE, 73, TASK_OFF, true);
        assert!(o.has(R_ORDER));
        assert!(c.nedges() >= 2);
    }

    #[test]
    fn rule6_consistent_order_and_non_irq_silent() {
        let c = core();
        for _ in 0..3 {
            let _ = acq(&c, 0, 0xc000, IRQSAFE, 80, IRQ, true);
            assert_eq!(acq(&c, 0, 0xc100, IRQSAFE, 81, IRQ, true).n, 0);
            c.release(0, 0xc100);
            c.release(0, 0xc000);
        }
        // Task-only inversion between non-IRQ classes is not reported.
        let _ = acq(&c, 0, 0xd000, PLAIN, 82, TASK_OFF, true);
        let _ = acq(&c, 0, 0xd100, PLAIN, 83, TASK_OFF, true);
        c.release(0, 0xd100);
        c.release(0, 0xd000);
        let _ = acq(&c, 0, 0xd100, PLAIN, 84, TASK_OFF, true);
        assert_eq!(acq(&c, 0, 0xd000, PLAIN, 85, TASK_OFF, true).n, 0);
    }

    #[test]
    fn rule7_nmi() {
        let c = core();
        assert!(acq(&c, 0, 0xe000, PLAIN, 90, NMI, true).has(R_NMI));
        // Try-lock in NMI is allowed.
        assert_eq!(acq(&c, 0, 0xe100, PLAIN, 91, NMI, false).n, 0);
        let mut o = Out::new();
        c.call_once(0xe200, 92, IRQ, &mut o);
        assert!(o.has(R_NMI));
        let mut o = Out::new();
        c.call_once(0xe300, 93, TASK_ON, &mut o);
        assert_eq!(o.n, 0);
    }

    #[test]
    fn assert_clear_slot() {
        let c = core();
        let mut o = Out::new();
        c.assert_clear(0, 0x11_0000, SLEEPSLOT, 5, &mut o);
        assert_eq!(o.n, 0);
        let _ = acq(&c, 0, 0x11_1000, PLAIN, 6, TASK_OFF, true);
        c.assert_clear(0, 0x11_0000, SLEEPSLOT, 5, &mut o);
        assert!(o.has(R_LEAK));
        assert_eq!(o.r[0].site_b, 6);
    }

    #[test]
    fn irq_save_nesting() {
        let c = core();
        let mut o = Out::new();
        // Properly nested.
        c.irq_save(0, 0x202, 7);
        c.irq_save(0, 0x002, 8);
        c.irq_restore(0, 0x002, 100, &mut o);
        c.irq_restore(0, 0x202, 101, &mut o);
        assert_eq!(o.n, 0);
        assert_eq!(c.save_depth(0), 0);
        // Interleaved.
        c.irq_save(0, 0x202, 7);
        c.irq_save(0, 0x002, 8);
        c.irq_restore(0, 0x202, 102, &mut o);
        assert!(o.has(R_NONNESTED));
        // Restore with an empty stack (save predates the checker): silent.
        let mut o = Out::new();
        c.irq_restore(3, 0x202, 103, &mut o);
        assert_eq!(o.n, 0);
        // The same interleaving at the same sites is reported once.
        c.save_n_reset_for_test(0);
        c.irq_save(0, 0x202, 7);
        c.irq_save(0, 0x002, 8);
        let mut o = Out::new();
        c.irq_restore(0, 0x202, 102, &mut o);
        assert_eq!(o.n, 0);
    }

    #[test]
    fn release_out_of_order_and_unknown() {
        let c = core();
        let _ = acq(&c, 0, 0xf000, PLAIN, 110, TASK_OFF, true);
        let _ = acq(&c, 0, 0xf100, PLAIN, 111, TASK_OFF, true);
        c.release(0, 0xf000); // out of order
        assert_eq!(c.held_depth(0), 1);
        c.release(0, 0xf100);
        assert_eq!(c.held_depth(0), 0);
        c.release(0, 0xdead_0000); // never seen
        assert_eq!(c.held_depth(0), 0);
    }

    #[test]
    fn stack_overflow_counted_not_fatal() {
        let c = core();
        for i in 0..(HELD_DEPTH + 3) { let _ = acq(&c, 0, 0x10_0000 + i * 0x100, PLAIN, 120, TASK_OFF, true); }
        assert_eq!(c.stack_overflow(), 3);
        assert_eq!(c.held_depth(0) as usize, HELD_DEPTH);
    }

    #[test]
    fn class_table_overflow_counted() {
        let c = core();
        for i in 0..(NCLASS + 5) { let _ = acq(&c, 0, 0x4000_0000 + i * 8, PLAIN, 130, TASK_OFF, false); c.release(0, 0x4000_0000 + i * 8); }
        assert_eq!(c.nclasses() as usize, NCLASS);
        assert_eq!(c.overflow(), 5);
    }
}
