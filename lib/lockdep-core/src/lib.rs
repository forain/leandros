//! lockdep-lite checker core (irqsys lane I2, design §5).
//!
//! Pure logic: a fixed open-addressed class table, per-class IRQ-usage flags,
//! a per-CPU held stack, a lock-order edge table and a per-CPU `irq_save`
//! stack. Everything is relaxed atomics, so one static instance is usable
//! from task and IRQ context with no lock of its own (a checker lock would
//! deadlock against the IRQ it is checking). Races between CPUs can only
//! lose or duplicate a report, never corrupt a table.
//!
//! Limits: an acquire makes an order edge from every lock held (not only the one taken last), but only
//! inversions of two classes are looked for, no longer circles. A pair of
//! classes is reported once: another inversion of the same two kinds shows only
//! when the first is fixed; the ones left out are counted ([`Core::suppressed`]).
//! A class without a key (one lock by its address) is given back when the table is full and nothing
//! has been learned from it (no edge, no IRQ use, no report, not held): see [`Core::evicted`].
//!
//! The kernel glue (hooks, context queries, logging, `/proc/lockdep`) lives
//! in `sched/src/lockdep.rs`; this crate knows nothing about it. A "site" is an
//! opaque `usize` (the kernel passes a `&'static Location` pointer).
#![cfg_attr(not(test), no_std)]

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

pub const NCLASS: usize = 8192;
pub const NEDGE: usize = 8192;
/// Slots looked at for one key. A lock without a key ([`Lock`]) has a class of its own, by its address, so the locks of objects that
/// are gone can fill the table in a long run. Each lock and unlock of any other object must not look through all of it then: it would take longer than the work.
pub const PROBE: usize = 64;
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
/// Added to the kind of a class that many locks share: its key is not an address of a lock but the caller's ([`Lock::key`]).
pub const KEYED: u32 = 0x100;

/// Class usage flags.
pub const F_IN_IRQ: u32 = 1;
pub const F_HELD_IRQ_ON: u32 = 2;
pub const F_ACROSS_WINDOW: u32 = 4;
/// A BLOCKING acquire in IRQ context (rule 2 counts only these; try-only IRQ users keep just F_IN_IRQ).
pub const F_IN_IRQ_BLOCK: u32 = 8;
/// The class is an end of an order edge: the table knows something about it, so its slot is not given back.
pub const F_LINKED: u32 = 16;

/// Rules (design §5 numbering; 8 = non-nested `irq_restore`).
pub const R_IRQ_TAKES_PLAIN: u32 = 1;
pub const R_IRQ_ON_VS_IN_IRQ: u32 = 2;
pub const R_ACROSS_WINDOW: u32 = 3;
pub const R_LEAK: u32 = 4;
pub const R_ORDER: u32 = 6;
pub const R_NMI: u32 = 7;
pub const R_NONNESTED: u32 = 8;
/// Two locks of one key held together, and the second acquire was not marked ([`Lock::nested`]).
pub const R_SAME_KEY: u32 = 9;
/// A marked acquire with a rank, with a lock of the same key held whose rank is not lower.
pub const R_RANK: u32 = 10;

pub fn rule_text(rule: u32) -> &'static str {
    match rule {
        R_IRQ_TAKES_PLAIN => "IRQ takes non-irqsave lock",
        R_IRQ_ON_VS_IN_IRQ => "{IN-HARDIRQ} vs {HARDIRQ-ON} (taken in IRQ and held with IRQs on)",
        R_ACROSS_WINDOW => "IRQ-taken lock held across an IRQ window",
        R_LEAK => "lock/irq-depth leak at exit",
        R_ORDER => "lock order inversion (ABBA)",
        R_NMI => "blocking lock or call_once in NMI/#MC",
        R_NONNESTED => "non-nested irq_restore",
        R_SAME_KEY => "second lock of the same kind, not marked as nested",
        R_RANK => "nested lock of the same kind out of rank order",
        _ => "?",
    }
}

pub fn kind_text(kind: u32) -> &'static str {
    match kind & !KEYED { IRQSAFE => "irqsafe", PLAIN => "plain", HANDROLLED => "handrolled", SLEEPSLOT => "sleepslot", _ => "?" }
}

/// The lock of an acquire. Its class is `key`, which all locks of a kind have in common, or with 0 its own address. The held stack
/// goes by the address in both cases, so a release needs only that.
#[derive(Clone, Copy)]
pub struct Lock {
    pub addr: usize,
    pub key: usize,
    /// The caller holds another lock of the same key and there is a rule which of the two comes first (written at that place).
    /// The locks stay one class: their order towards all other locks is checked as before.
    pub nested: bool,
    /// With `nested`: the place's order of the locks of the kind (higher is taken later). 0 = no rank, not checked.
    /// A marked acquire with a rank must be higher than the rank of every lock of the kind held that has one.
    pub rank: u32,
}
impl Lock {
    pub const fn at(addr: usize) -> Lock { Lock { addr, key: 0, nested: false, rank: 0 } }
}

/// Context of an acquire, supplied by the glue.
#[derive(Clone, Copy, Default)]
pub struct Ctx {
    pub in_irq: bool,
    pub irq_on: bool,
    pub in_nmi: bool,
}

/// One finding. `key` is the class address (0 for rule 8); `site_a`/`site_b`
/// are the two code sites involved (0 = none). Rule 6: the inner acquire here, and the one of the opposite order.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Report {
    pub rule: u32,
    pub key: usize,
    pub kind: u32,
    pub site_a: usize,
    pub site_b: usize,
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
    site_irqb: AtomicUsize,
    site_on: AtomicUsize,
    site_win: AtomicUsize,
}

impl Class {
    const fn new() -> Self {
        Class {
            key: AtomicUsize::new(0), kind: AtomicU32::new(0), flags: AtomicU32::new(0), rep: AtomicU32::new(0),
            site: AtomicUsize::new(0), site_irq: AtomicUsize::new(0), site_irqb: AtomicUsize::new(0), site_on: AtomicUsize::new(0),
            site_win: AtomicUsize::new(0),
        }
    }
}

struct PerCpu {
    /// Class index + 1 per held entry.
    held: [AtomicU32; HELD_DEPTH],
    /// Address of the lock and site of the acquire, per held entry.
    addr: [AtomicUsize; HELD_DEPTH],
    site: [AtomicUsize; HELD_DEPTH],
    rank: [AtomicU32; HELD_DEPTH],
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
            held: [const { AtomicU32::new(0) }; HELD_DEPTH],
            addr: [const { AtomicUsize::new(0) }; HELD_DEPTH], site: [const { AtomicUsize::new(0) }; HELD_DEPTH],
            rank: [const { AtomicU32::new(0) }; HELD_DEPTH], n: AtomicU32::new(0),
            irq_mark: [const { AtomicU32::new(0) }; IRQ_NEST_MAX], irq_n: AtomicU32::new(0),
            saves: [const { AtomicUsize::new(0) }; SAVE_DEPTH], save_sites: [const { AtomicUsize::new(0) }; SAVE_DEPTH], save_n: AtomicU32::new(0),
        }
    }
}

pub struct Core {
    classes: [Class; NCLASS],
    /// `((from + 1) << 32) | (to + 1)`, 0 = empty; [`EDGE_TOLD`]: its inversion was reported.
    edges: [core::sync::atomic::AtomicU64; NEDGE],
    /// The acquire of `to` that made the edge.
    edge_sites: [AtomicUsize; NEDGE],
    cpus: [PerCpu; MAX_CPUS],
    /// Rule, class index + 1 (0 = none), the two sites. A reader may see two reports mixed in a slot that is used again, so the key and
    /// the kind, which only make sense together, come from the class, where they never change.
    reports: [[AtomicUsize; 4]; NREPORT],
    nreports: AtomicU32,
    overflow: AtomicU32,
    edge_full: AtomicU32,
    evicted: AtomicU32,
    suppressed: AtomicU32,
    stack_overflow: AtomicU32,
    nclasses: AtomicU32,
    nedges: AtomicU32,
    nonnested: AtomicU32,
    /// Pairs of sites already reported for rules 8 and 9 (small open table).
    seen: [AtomicUsize; 64],
}

const EDGE_TOLD: u64 = 1 << 63;

#[inline]
fn hash(key: usize) -> usize {
    // (the upper bits: the lower ones of objects at regular distances are all the same)
    ((key >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as usize)) >> 32
}

#[inline]
fn edge_hash(e: u64) -> usize { hash(e as usize) ^ hash(e as usize >> 17) }

#[cfg(test)]
std::thread_local! { static STEPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) }; }

/// The slots of a table of `n` where an entry with hash `h` may be. Nothing is ever removed, so a free slot ends the search.
#[inline]
fn slots(h: usize, n: usize) -> impl Iterator<Item = usize> {
    (0..PROBE).map(move |d| {
        #[cfg(test)] STEPS.with(|s| s.set(s.get() + 1));
        (h % n + d) % n
    })
}

impl Core {
    pub const fn new() -> Self {
        Core {
            classes: [const { Class::new() }; NCLASS],
            edges: [const { core::sync::atomic::AtomicU64::new(0) }; NEDGE],
            edge_sites: [const { AtomicUsize::new(0) }; NEDGE],
            cpus: [const { PerCpu::new() }; MAX_CPUS],
            reports: [const { [const { AtomicUsize::new(0) }; 4] }; NREPORT],
            nreports: AtomicU32::new(0),
            overflow: AtomicU32::new(0),
            edge_full: AtomicU32::new(0),
            evicted: AtomicU32::new(0),
            suppressed: AtomicU32::new(0),
            stack_overflow: AtomicU32::new(0),
            nclasses: AtomicU32::new(0),
            nedges: AtomicU32::new(0),
            nonnested: AtomicU32::new(0),
            seen: [const { AtomicUsize::new(0) }; 64],
        }
    }

    fn cpu(&self, c: usize) -> &PerCpu { &self.cpus[c.min(MAX_CPUS - 1)] }

    /// Find or create the class of `key`. `None` when all its slots are taken (counted): that lock is not checked.
    fn class(&self, key: usize, kind: u32, site: usize) -> Option<usize> {
        for i in slots(hash(key), NCLASS) {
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
        }
        // Full: give back the slot of a class that knows nothing (a lock of an object that is gone, mostly). The slot stays in its
        // place, so that no search is cut short.
        if kind & KEYED == 0 {
            for i in slots(hash(key), NCLASS) {
                let c = &self.classes[i];
                let k = c.key.load(Relaxed);
                if k == 0 || c.kind.load(Relaxed) & KEYED != 0 { continue; }
                if c.flags.load(Relaxed) & (F_IN_IRQ | F_ACROSS_WINDOW | F_LINKED) != 0 || c.rep.load(Relaxed) != 0 || self.held_anywhere(i) { continue; }
                c.flags.store(0, Relaxed);
                if c.key.compare_exchange(k, key, Relaxed, Relaxed).is_ok() {
                    c.kind.store(kind, Relaxed);
                    c.site.store(site, Relaxed);
                    self.evicted.fetch_add(1, Relaxed);
                    return Some(i);
                }
            }
        }
        self.overflow.fetch_add(1, Relaxed);
        None
    }

    /// Is class `ci` on the held stack of any CPU?
    fn held_anywhere(&self, ci: usize) -> bool {
        self.cpus.iter().any(|pc| (0..(pc.n.load(Relaxed) as usize).min(HELD_DEPTH)).any(|j| pc.held[j].load(Relaxed) as usize == ci + 1))
    }

    fn record(&self, r: &Report, class: Option<usize>) {
        let i = self.nreports.fetch_add(1, Relaxed) as usize % NREPORT;
        let s = &self.reports[i];
        s[0].store(r.rule as usize, Relaxed);
        s[1].store(class.map_or(0, |c| c + 1), Relaxed);
        s[2].store(r.site_a, Relaxed);
        s[3].store(r.site_b, Relaxed);
    }

    /// Report `rule` against class `ci` once.
    fn emit(&self, out: &mut Out, ci: usize, rule: u32, site_a: usize, site_b: usize) {
        let c = &self.classes[ci];
        let bit = 1u32 << rule;
        if c.rep.fetch_or(bit, Relaxed) & bit != 0 { return; }
        let r = Report { rule, key: c.key.load(Relaxed), kind: c.kind.load(Relaxed), site_a, site_b };
        self.record(&r, Some(ci));
        out.push(r);
    }

    fn push(&self, cpu: &PerCpu, ci: usize, addr: usize, site: usize, rank: u32) {
        let n = cpu.n.load(Relaxed) as usize;
        if n >= HELD_DEPTH { self.stack_overflow.fetch_add(1, Relaxed); return; }
        cpu.held[n].store(ci as u32 + 1, Relaxed);
        cpu.addr[n].store(addr, Relaxed);
        cpu.site[n].store(site, Relaxed);
        cpu.rank[n].store(rank, Relaxed);
        cpu.n.store(n as u32 + 1, Relaxed);
    }

    fn set_flag(&self, ci: usize, flag: u32, site: usize) -> u32 {
        let c = &self.classes[ci];
        let old = c.flags.fetch_or(flag, Relaxed);
        if old & flag == 0 {
            match flag {
                F_IN_IRQ => c.site_irq.store(site, Relaxed),
                F_IN_IRQ_BLOCK => c.site_irqb.store(site, Relaxed),
                F_HELD_IRQ_ON => c.site_on.store(site, Relaxed),
                _ => c.site_win.store(site, Relaxed),
            }
        }
        old
    }

    /// An acquire of `lock` (kind `kind`) at `site` on `cpu`.
    /// `blocking`: a lock() that may spin; false for a successful try-lock
    /// (recorded as held, no order or blocking-context checks).
    pub fn acquire(&self, cpu: usize, lock: Lock, kind: u32, site: usize, ctx: Ctx, blocking: bool, out: &mut Out) {
        let keyed = lock.key != 0;
        let class = if keyed { self.class(lock.key, kind | KEYED, site) } else { self.class(lock.addr, kind, site) };
        let Some(ci) = class else { return };
        let c = &self.classes[ci];
        let pc = self.cpu(cpu);

        if ctx.in_nmi && blocking {
            self.emit(out, ci, R_NMI, site, 0);
        }
        if ctx.in_irq {
            if (blocking && kind != IRQSAFE) || kind == SLEEPSLOT {
                self.emit(out, ci, R_IRQ_TAKES_PLAIN, site, 0);
            }
            self.set_flag(ci, F_IN_IRQ, site);
            if blocking { self.set_flag(ci, F_IN_IRQ_BLOCK, site); }
            let f = c.flags.load(Relaxed);
            if blocking && f & F_HELD_IRQ_ON != 0 {
                self.emit(out, ci, R_IRQ_ON_VS_IN_IRQ, c.site_on.load(Relaxed), site);
            }
            if f & F_ACROSS_WINDOW != 0 && blocking {
                self.emit(out, ci, R_ACROSS_WINDOW, c.site_win.load(Relaxed), site);
            }
        } else if ctx.irq_on && kind != IRQSAFE {
            self.set_flag(ci, F_HELD_IRQ_ON, site);
            if c.flags.load(Relaxed) & F_IN_IRQ_BLOCK != 0 {
                self.emit(out, ci, R_IRQ_ON_VS_IN_IRQ, c.site_irqb.load(Relaxed), site);
            }
        }

        // Lock order: every held class -> this one (so that A, C, B and later B, A is seen, and not only C -> B).
        if blocking {
            let n = pc.n.load(Relaxed) as usize;
            for i in (0..n.min(HELD_DEPTH)).rev() {
                let p = pc.held[i].load(Relaxed) as usize;
                if p != 0 && p - 1 != ci {
                    self.edge(p - 1, ci, site, out);
                }
            }
            if keyed {
                // The mark is for another lock of the kind. This very lock would wait for itself.
                let wrong = |i: &usize| pc.held[*i].load(Relaxed) as usize == ci + 1 && (!lock.nested || pc.addr[*i].load(Relaxed) == lock.addr);
                for i in (0..n.min(HELD_DEPTH)).rev().filter(wrong) {
                    let first = pc.site[i].load(Relaxed);
                    if self.first_time(R_SAME_KEY, site, first) {
                        let r = Report { rule: R_SAME_KEY, key: lock.key, kind: c.kind.load(Relaxed), site_a: site, site_b: first };
                        self.record(&r, Some(ci));
                        out.push(r);
                    }
                }
                if lock.nested && lock.rank != 0 {
                    for i in (0..n.min(HELD_DEPTH)).rev() {
                        let r = pc.rank[i].load(Relaxed);
                        if pc.held[i].load(Relaxed) as usize == ci + 1 && r != 0 && r >= lock.rank {
                            let first = pc.site[i].load(Relaxed);
                            if self.first_time(R_RANK, site, first) {
                                let r = Report { rule: R_RANK, key: lock.key, kind: c.kind.load(Relaxed), site_a: site, site_b: first };
                                self.record(&r, Some(ci));
                                out.push(r);
                            }
                        }
                    }
                }
            }
        }
        self.push(pc, ci, lock.addr, site, lock.rank);
    }

    /// `b` is taken at `site` with `a` held.
    fn edge(&self, a: usize, b: usize, site: usize, out: &mut Out) {
        self.classes[a].flags.fetch_or(F_LINKED, Relaxed);
        self.classes[b].flags.fetch_or(F_LINKED, Relaxed);
        let fwd = ((a as u64 + 1) << 32) | (b as u64 + 1);
        let rev = ((b as u64 + 1) << 32) | (a as u64 + 1);
        let mut fwd_at = None;
        let mut slot = None;
        for i in slots(edge_hash(fwd), NEDGE) {
            let v = self.edges[i].load(Relaxed) & !EDGE_TOLD;
            if v == fwd { fwd_at = Some(i); break; }
            if v == 0 { slot = Some(i); break; }
        }
        if fwd_at.is_none() {
            match slot {
                Some(s) => {
                    if self.edges[s].compare_exchange(0, fwd, Relaxed, Relaxed).is_ok() {
                        self.edge_sites[s].store(site, Relaxed);
                        self.nedges.fetch_add(1, Relaxed);
                        fwd_at = Some(s);
                    }
                }
                None => { self.edge_full.fetch_add(1, Relaxed); }
            }
        }
        // Reverse edge present: ABBA, if either class is IRQ-used or stands for many locks. (Two single locks that no interrupt
        // takes are left out as before: a class by address may be two objects, one after the other.) Once per pair, not once per
        // class: a class with a key has all the inversions of its locks.
        let Some(rev_at) = self.find_edge(rev) else { return };
        let (ca, cb) = (&self.classes[a], &self.classes[b]);
        if (ca.flags.load(Relaxed) | cb.flags.load(Relaxed)) & F_IN_IRQ == 0 && (ca.kind.load(Relaxed) | cb.kind.load(Relaxed)) & KEYED == 0 { return; }
        if self.edges[rev_at].fetch_or(EDGE_TOLD, Relaxed) & EDGE_TOLD != 0 { self.suppressed.fetch_add(1, Relaxed); return; }
        if let Some(i) = fwd_at { self.edges[i].fetch_or(EDGE_TOLD, Relaxed); }
        let r = Report { rule: R_ORDER, key: cb.key.load(Relaxed), kind: cb.kind.load(Relaxed), site_a: site, site_b: self.edge_sites[rev_at].load(Relaxed) };
        self.record(&r, Some(b));
        out.push(r);
    }

    fn find_edge(&self, e: u64) -> Option<usize> {
        for i in slots(edge_hash(e), NEDGE) {
            let v = self.edges[i].load(Relaxed) & !EDGE_TOLD;
            if v == e { return Some(i); }
            if v == 0 { return None; }
        }
        None
    }

    /// Release of the lock at `addr` on `cpu`. Unknown or already-popped locks are
    /// ignored (acquired before the checker was on, or migrated).
    pub fn release(&self, cpu: usize, addr: usize) {
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed) as usize;
        let mut i = n;
        while i > 0 {
            if pc.addr[i - 1].load(Relaxed) == addr {
                // Remove entry i-1, keeping order.
                for j in i..n {
                    pc.held[j - 1].store(pc.held[j].load(Relaxed), Relaxed);
                    pc.addr[j - 1].store(pc.addr[j].load(Relaxed), Relaxed);
                    pc.site[j - 1].store(pc.site[j].load(Relaxed), Relaxed);
                    pc.rank[j - 1].store(pc.rank[j].load(Relaxed), Relaxed);
                }
                pc.n.store(n as u32 - 1, Relaxed);
                return;
            }
            i -= 1;
        }
    }

    /// A slot acquire that requires the caller to hold nothing (`QUIESCE_TGID`):
    /// any held lock is a finding against the slot's class.
    pub fn assert_clear(&self, cpu: usize, key: usize, kind: u32, site: usize, out: &mut Out) {
        let pc = self.cpu(cpu);
        let n = pc.n.load(Relaxed) as usize;
        if n == 0 { return; }
        let Some(ci) = self.class(key, kind, site) else { return };
        self.emit(out, ci, R_LEAK, site, pc.site[n - 1].load(Relaxed));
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
            if c.flags.load(Relaxed) & F_IN_IRQ_BLOCK != 0 {
                self.emit(out, ci, R_ACROSS_WINDOW, site, c.site_irqb.load(Relaxed));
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
            // The innermost pending save names who left it open.
            let open = if sn != 0 { pc.save_sites[(sn as usize).min(SAVE_DEPTH) - 1].load(Relaxed) } else { 0 };
            pc.save_n.store(0, Relaxed);
            self.report8(site, open, out);
        }
    }

    /// Was this finding, which belongs to no class or not to the class alone, not reported yet? Once the table is
    /// full, new ones are only counted, as overflow: a place that repeats its finding would flood the console.
    fn first_time(&self, rule: u32, site: usize, site_b: usize) -> bool {
        let sig = (site ^ site_b.wrapping_mul(0x9E37_79B1) ^ (rule as usize) << 56) | 1;
        let mut i = hash(sig) % 64;
        for _ in 0..64 {
            let v = self.seen[i].load(Relaxed);
            if v == sig { return false; }
            if v == 0 {
                if self.seen[i].compare_exchange(0, sig, Relaxed, Relaxed).is_ok() { return true; }
                continue;
            }
            i = (i + 1) % 64;
        }
        self.overflow.fetch_add(1, Relaxed);
        false
    }

    fn report8(&self, site: usize, site_b: usize, out: &mut Out) {
        self.nonnested.fetch_add(1, Relaxed);
        if !self.first_time(R_NONNESTED, site, site_b) { return; }
        let r = Report { rule: R_NONNESTED, key: 0, kind: 0, site_a: site, site_b };
        self.record(&r, None);
        out.push(r);
    }

    /// `irq_save` returned `flags` at `site`.
    pub fn irq_save(&self, cpu: usize, flags: usize, site: usize) {
        let pc = self.cpu(cpu);
        let n = pc.save_n.load(Relaxed) as usize;
        if n < SAVE_DEPTH { pc.saves[n].store(flags, Relaxed); pc.save_sites[n].store(site, Relaxed); }
        pc.save_n.store(n as u32 + 1, Relaxed);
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
    /// Classes given back to a new lock when the table was full.
    pub fn evicted(&self) -> u32 { self.evicted.load(Relaxed) }
    /// Inversions of a pair that was reported before (not reported again).
    pub fn suppressed(&self) -> u32 { self.suppressed.load(Relaxed) }
    pub fn stack_overflow(&self) -> u32 { self.stack_overflow.load(Relaxed) }
    pub fn nonnested(&self) -> u32 { self.nonnested.load(Relaxed) }
    pub fn nreports(&self) -> u32 { self.nreports.load(Relaxed) }
    pub fn held_depth(&self, cpu: usize) -> u32 { self.cpu(cpu).n.load(Relaxed) }
    #[doc(hidden)]
    pub fn save_n_reset_for_test(&self, cpu: usize) { self.cpu(cpu).save_n.store(0, Relaxed); }
    pub fn save_depth(&self, cpu: usize) -> u32 { self.cpu(cpu).save_n.load(Relaxed) }

    /// Held-stack entry `i` of `cpu` (0 = oldest): `(key, kind, site of the acquire)`.
    pub fn held_at(&self, cpu: usize, i: usize) -> Option<(usize, u32, usize)> {
        let pc = self.cpu(cpu);
        if i >= pc.n.load(Relaxed) as usize || i >= HELD_DEPTH { return None; }
        let ci = pc.held[i].load(Relaxed) as usize;
        if ci == 0 { return None; }
        let c = &self.classes[ci - 1];
        Some((c.key.load(Relaxed), c.kind.load(Relaxed), pc.site[i].load(Relaxed)))
    }

    /// Held depth recorded at the innermost hard-IRQ entry on `cpu` (0 if none).
    pub fn irq_mark_depth(&self, cpu: usize) -> usize {
        let pc = self.cpu(cpu);
        let k = pc.irq_n.load(Relaxed) as usize;
        if k == 0 || k > IRQ_NEST_MAX { return 0; }
        pc.irq_mark[k - 1].load(Relaxed) as usize
    }

    /// Interrupts entered but not left, and saves not restored, on `cpu`.
    pub fn pending(&self, cpu: usize) -> (u32, u32) {
        let pc = self.cpu(cpu);
        (pc.irq_n.load(Relaxed), pc.save_n.load(Relaxed))
    }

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
        let (key, kind) = match s[1].load(Relaxed) {
            0 => (0, 0),
            c => (self.classes[c - 1].key.load(Relaxed), self.classes[c - 1].kind.load(Relaxed)),
        };
        Some(Report { rule: s[0].load(Relaxed) as u32, key, kind, site_a: s[2].load(Relaxed), site_b: s[3].load(Relaxed) })
    }

    /// Edge `i` (table slot) as key and kind of both classes: `[from, to]`.
    pub fn edge_at(&self, i: usize) -> Option<[(usize, u32); 2]> {
        let v = self.edges.get(i)?.load(Relaxed) & !EDGE_TOLD;
        if v == 0 { return None; }
        let (a, b) = ((v >> 32) as usize - 1, (v & 0xffff_ffff) as usize - 1);
        Some([a, b].map(|c| (self.classes[c].key.load(Relaxed), self.classes[c].kind.load(Relaxed))))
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

    fn acq(c: &Core, cpu: usize, addr: usize, kind: u32, site: usize, ctx: Ctx, blocking: bool) -> Out {
        let mut o = Out::new();
        c.acquire(cpu, Lock::at(addr), kind, site, ctx, blocking, &mut o);
        o
    }

    const RING: usize = 0x9_0000;
    /// A lock of the kind `RING`, taken by a task.
    fn ring(c: &Core, cpu: usize, addr: usize, site: usize, nested: bool, blocking: bool) -> Out {
        let mut o = Out::new();
        c.acquire(cpu, Lock { addr, key: RING, nested, rank: 0 }, PLAIN, site, TASK_OFF, blocking, &mut o);
        o
    }

    #[test]
    fn locks_of_a_key_are_one_class() {
        let c = core();
        for i in 0..3 * NCLASS {
            let a = 0x4000_0000 + i * 64;
            assert_eq!(acq(&c, 0, 0x5000, PLAIN, 1, TASK_OFF, true).n, 0);
            assert_eq!(ring(&c, 0, a, 2, false, true).n, 0);
            c.release(0, a);
            c.release(0, 0x5000);
        }
        assert_eq!((c.nclasses(), c.nedges(), c.overflow(), c.held_depth(0)), (2, 1, 0, 0));
    }

    /// The two orders come from different locks of the kind, which are never held together, and no interrupt takes any of them.
    #[test]
    fn abba_between_a_kind_and_another_lock() {
        let c = core();
        let _ = ring(&c, 0, 0x100, 1, false, true);
        assert_eq!(acq(&c, 0, 0x5000, PLAIN, 2, TASK_OFF, true).n, 0);
        c.release(0, 0x5000);
        c.release(0, 0x100);
        let _ = acq(&c, 1, 0x5000, PLAIN, 3, TASK_OFF, true);
        let o = ring(&c, 1, 0x200, 4, false, true);
        assert_eq!((o.n, o.r[0].rule, o.r[0].key, o.r[0].kind, o.r[0].site_a, o.r[0].site_b), (1, R_ORDER, RING, PLAIN | KEYED, 4, 2));
        c.release(1, 0x200);
        // Once for this pair ...
        assert_eq!(ring(&c, 1, 0x300, 4, false, true).n, 0);
        c.release(1, 0x300);
        c.release(1, 0x5000);
        // ... and the next lock that is on both sides of the kind is a finding of its own, in the other direction too.
        let _ = acq(&c, 1, 0x6000, PLAIN, 5, TASK_OFF, true);
        assert_eq!(ring(&c, 1, 0x100, 6, false, true).n, 0);
        c.release(1, 0x100);
        c.release(1, 0x6000);
        let _ = ring(&c, 0, 0x400, 7, false, true);
        let o = acq(&c, 0, 0x6000, PLAIN, 8, TASK_OFF, true);
        assert_eq!((o.n, o.r[0].rule, o.r[0].site_a, o.r[0].site_b), (1, R_ORDER, 8, 6));
    }

    #[test]
    fn two_locks_of_a_kind_need_the_mark() {
        let c = core();
        let _ = ring(&c, 0, 0x100, 1, false, true);
        let o = ring(&c, 0, 0x200, 2, false, true);
        assert_eq!((o.n, o.r[0].rule, o.r[0].site_a, o.r[0].site_b), (1, R_SAME_KEY, 2, 1));
        c.release(0, 0x200);
        // Reported once; another place is another finding, also with a lock in between.
        assert_eq!(ring(&c, 0, 0x200, 2, false, true).n, 0);
        c.release(0, 0x200);
        let _ = acq(&c, 0, 0x5000, PLAIN, 3, TASK_OFF, false);
        assert!(ring(&c, 0, 0x200, 4, false, true).has(R_SAME_KEY));
        c.release(0, 0x200);
        c.release(0, 0x5000);
        // A try-lock does not wait.
        assert_eq!(ring(&c, 0, 0x200, 5, false, false).n, 0);
        c.release(0, 0x200);
        c.release(0, 0x100);
        // One after the other is not together.
        assert_eq!(ring(&c, 0, 0x200, 6, false, true).n, 0);
    }

    #[test]
    fn the_mark_is_for_its_place_only() {
        let c = core();
        let _ = ring(&c, 0, 0x100, 1, false, true);
        assert_eq!(ring(&c, 0, 0x200, 2, true, true).n, 0);
        // The order of the marked lock towards others is still the kind's.
        let _ = acq(&c, 0, 0x5000, PLAIN, 3, TASK_OFF, true);
        c.release(0, 0x5000);
        // The right one of the two goes, whatever the order.
        c.release(0, 0x100);
        assert_eq!(c.held_at(0, 0).map(|h| h.2), Some(2));
        c.release(0, 0x200);
        assert_eq!(c.held_depth(0), 0);
        let _ = acq(&c, 1, 0x5000, PLAIN, 4, TASK_OFF, true);
        assert!(ring(&c, 1, 0x300, 5, false, true).has(R_ORDER));
        assert!(ring(&c, 1, 0x400, 6, false, true).has(R_SAME_KEY));
    }

    /// Two inversions of one pair of classes with an interrupt, then of another pair with the same lock: each is reported.
    #[test]
    fn each_inverted_pair_is_reported() {
        let c = core();
        for b in [0xb100, 0xb200] {
            let _ = acq(&c, 0, 0xb000, IRQSAFE, 70, IRQ, true);
            let _ = acq(&c, 0, b, IRQSAFE, 71, IRQ, true);
            c.release(0, b);
            c.release(0, 0xb000);
            let _ = acq(&c, 1, b, IRQSAFE, 72, TASK_OFF, true);
            assert!(acq(&c, 1, 0xb000, IRQSAFE, 73, TASK_OFF, true).has(R_ORDER));
            c.release(1, 0xb000);
            c.release(1, b);
        }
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
    fn rule2_try_in_irq_is_not_a_report() {
        let c = core();
        // IRQ only try-locks; task takes it blocking with IRQs on: no report.
        let o = acq(&c, 0, 0x7000, PLAIN, 30, IRQ, false);
        assert!(!o.has(R_IRQ_ON_VS_IN_IRQ));
        c.release(0, 0x7000);
        assert!(!acq(&c, 0, 0x7000, PLAIN, 31, TASK_ON, true).has(R_IRQ_ON_VS_IN_IRQ));
        // Reverse order (task first, then IRQ try): silent too.
        let c = core();
        let _ = acq(&c, 0, 0x7100, PLAIN, 32, TASK_ON, true);
        c.release(0, 0x7100);
        assert!(!acq(&c, 0, 0x7100, PLAIN, 33, IRQ, false).has(R_IRQ_ON_VS_IN_IRQ));
    }

    #[test]
    fn rule2_blocking_in_irq_reports() {
        let c = core();
        let _ = acq(&c, 0, 0x7200, PLAIN, 34, IRQ, true);
        c.release(0, 0x7200);
        assert!(acq(&c, 0, 0x7200, PLAIN, 35, TASK_ON, true).has(R_IRQ_ON_VS_IN_IRQ));
        let c = core();
        let _ = acq(&c, 0, 0x7300, PLAIN, 36, TASK_ON, true);
        c.release(0, 0x7300);
        assert!(acq(&c, 0, 0x7300, PLAIN, 37, IRQ, true).has(R_IRQ_ON_VS_IN_IRQ));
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

    /// The mark does not cover a lock that is already held itself.
    #[test]
    fn the_mark_does_not_hide_a_self_deadlock() {
        let c = core();
        let _ = ring(&c, 0, 0x100, 1, false, true);
        assert_eq!(ring(&c, 0, 0x200, 2, true, true).n, 0);
        assert!(ring(&c, 0, 0x100, 3, true, true).has(R_SAME_KEY));
    }

    #[test]
    fn a_full_once_table_is_silent() {
        let c = core();
        let two = |site| {
            let _ = ring(&c, 0, 0x100, 1, false, true);
            let n = ring(&c, 0, 0x200, site, false, true).n;
            c.release(0, 0x200);
            c.release(0, 0x100);
            n
        };
        assert_eq!((0..64).map(|i| two(1000 + i * 8)).sum::<usize>(), 64);
        assert_eq!((0..1000).map(|_| two(9000)).sum::<usize>(), 0);
        assert_eq!((c.nreports(), c.overflow()), (64, 1000));
    }

    /// Reports of a named and of an unnamed class go through the same slots while another thread reads them.
    #[test]
    fn a_report_never_mixes_key_and_kind() {
        let c = core();
        let done = core::sync::atomic::AtomicBool::new(false);
        let (a, b) = (c.class(RING, PLAIN | KEYED, 1).unwrap(), c.class(0x5000, PLAIN, 1).unwrap());
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..400_000 {
                    // Every third one: no divisor of NREPORT, so each slot changes its class.
                    let (ci, key, kind) = if i % 3 == 0 { (a, RING, PLAIN | KEYED) } else { (b, 0x5000, PLAIN) };
                    c.record(&Report { rule: R_ORDER, key, kind, site_a: 1, site_b: 2 }, Some(ci));
                }
                done.store(true, Relaxed);
            });
            while !done.load(Relaxed) {
                for r in (0..NREPORT).filter_map(|i| c.report_at(i)) {
                    assert!([(RING, PLAIN | KEYED), (0x5000, PLAIN), (0, 0)].contains(&(r.key, r.kind)), "{r:?}");
                }
            }
        });
    }

    /// A table full of locks that are gone: new locks get the slots back, and are checked.
    #[test]
    fn dead_locks_give_their_classes_back() {
        let c = core();
        for i in 0..(NCLASS + 5) { let _ = acq(&c, 0, 0x4000_0000 + i * 8, PLAIN, 130, TASK_OFF, false); c.release(0, 0x4000_0000 + i * 8); }
        // Every key has a class, a few by a slot that was given back.
        assert_eq!(c.nclasses() as usize + c.evicted() as usize + c.overflow() as usize, NCLASS + 5);
        assert!(c.evicted() >= 5 && c.overflow() == 0 && c.nclasses() as usize <= NCLASS, "{} evicted {} overflow", c.evicted(), c.overflow());
        // A new lock after the table was full is checked: an interrupt user and a task user of it.
        let late = 0x7000_0000;
        assert!(acq(&c, 0, late, PLAIN, 131, IRQ, true).has(R_IRQ_TAKES_PLAIN));
    }

    /// Classes that hold something learnt are kept, and so are those on a held stack: then the table is full and the count is overflow.
    #[test]
    fn classes_with_edges_or_held_are_not_given_back() {
        let c = core();
        // Pairs with an edge; the first of each is held, too.
        let mut n = 0;
        let mut i = 0;
        while n < NCLASS {
            let (a, b) = (0x4000_0000 + i * 16, 0x4000_0000 + i * 16 + 8);
            let _ = acq(&c, 0, a, PLAIN, 1, TASK_OFF, true);
            let _ = acq(&c, 0, b, PLAIN, 2, TASK_OFF, true);
            c.release(0, b);
            c.release(0, a);
            i += 1;
            n = c.nclasses() as usize;
        }
        let linked = |c: &Core| (0..NCLASS).filter(|&s| c.class_at(s).is_some_and(|x| x.2 & F_LINKED != 0)).count();
        let before = linked(&c);
        // More locks without a place: they take each other's slots, never those of the classes with an edge.
        for k in 0..2000 { let _ = acq(&c, 0, 0x6000_0000 + k * 8, PLAIN, 3, TASK_OFF, false); c.release(0, 0x6000_0000 + k * 8); }
        assert!(c.overflow() > 0, "overflow {}", c.overflow());
        assert_eq!(linked(&c), before);
        assert!(before > NCLASS * 9 / 10, "{} linked", before);
        // A held one stays too.
        let d = core();
        for k in 0..NCLASS { let _ = acq(&d, 0, 0x4000_0000 + k * 8, PLAIN, 130, TASK_OFF, false); d.release(0, 0x4000_0000 + k * 8); }
        let _ = acq(&d, 1, 0x4000_0000, PLAIN, 130, TASK_OFF, false); // held on cpu 1
        for k in 0..4 * NCLASS { let a = 0x5000_0000 + k * 8; let _ = acq(&d, 0, a, PLAIN, 130, TASK_OFF, false); d.release(0, a); }
        assert_eq!(d.held_at(1, 0).map(|h| h.0), Some(0x4000_0000));
    }

    /// A, C, B held and later B then A: the order A before B is known from the first, whatever lies between.
    #[test]
    fn an_inversion_against_a_lock_below_the_innermost() {
        let c = core();
        // A is used in an interrupt, so its inversions are reported.
        let _ = acq(&c, 0, 0xa000, IRQSAFE, 1, IRQ, true);
        c.release(0, 0xa000);
        let _ = acq(&c, 0, 0xa000, IRQSAFE, 2, TASK_OFF, true);
        let _ = acq(&c, 0, 0xc000, IRQSAFE, 3, TASK_OFF, true);
        let _ = acq(&c, 0, 0xb000, IRQSAFE, 4, TASK_OFF, true);
        c.release(0, 0xb000);
        c.release(0, 0xc000);
        c.release(0, 0xa000);
        let _ = acq(&c, 1, 0xb000, IRQSAFE, 5, TASK_OFF, true);
        let o = acq(&c, 1, 0xa000, IRQSAFE, 6, TASK_OFF, true);
        assert_eq!((o.n, o.r[0].rule, o.r[0].site_a, o.r[0].site_b), (1, R_ORDER, 6, 4));
    }

    /// The second inversion of a pair is not reported, but counted.
    #[test]
    fn repeated_inversions_are_counted() {
        let c = core();
        let _ = acq(&c, 0, 0xa000, IRQSAFE, 1, IRQ, true);
        let _ = acq(&c, 0, 0xb000, IRQSAFE, 2, IRQ, true);
        c.release(0, 0xb000);
        c.release(0, 0xa000);
        assert_eq!(c.suppressed(), 0);
        for k in 0..3 {
            let _ = acq(&c, 1, 0xb000, IRQSAFE, 5, TASK_OFF, true);
            let o = acq(&c, 1, 0xa000, IRQSAFE, 6, TASK_OFF, true);
            assert_eq!(o.n, (k == 0) as usize);
            c.release(1, 0xa000);
            c.release(1, 0xb000);
        }
        assert_eq!(c.suppressed(), 2);
    }

    /// The mark with a rank: the order of the marked locks is checked, not only that there is one.
    #[test]
    fn the_mark_with_a_rank_is_checked() {
        let c = core();
        let ranked = |c: &Core, addr: usize, site: usize, rank: u32| {
            let mut o = Out::new();
            c.acquire(0, Lock { addr, key: RING, nested: rank != 0 && addr != 0x100, rank }, PLAIN, site, TASK_OFF, true, &mut o);
            o
        };
        let _ = ranked(&c, 0x100, 1, 5);
        assert_eq!(ranked(&c, 0x200, 2, 6).n, 0);
        assert_eq!(ranked(&c, 0x300, 3, 9).n, 0);
        c.release(0, 0x300); c.release(0, 0x200); c.release(0, 0x100);
        // Against the rank of a held lock.
        let _ = ranked(&c, 0x100, 4, 5);
        let o = ranked(&c, 0x200, 5, 5);
        assert_eq!((o.n, o.r[0].rule, o.r[0].site_a, o.r[0].site_b), (1, R_RANK, 5, 4));
        c.release(0, 0x200);
        let o = ranked(&c, 0x200, 6, 3);
        assert!(o.has(R_RANK));
        // A mark without a rank is as before.
        c.release(0, 0x200); c.release(0, 0x100);
        let _ = ring(&c, 0, 0x100, 7, false, true);
        assert_eq!(ring(&c, 0, 0x200, 8, true, true).n, 0);
    }

    /// The table is full after a long run: a lock without a class costs a few looks, not one at each slot.
    #[test]
    fn a_full_table_is_not_searched_through() {
        // objects of 192 bytes, objects a page apart
        for step in [192, 4096] {
            let c = core();
            for i in 0..4 * NCLASS { let k = 0x4000_0000 + i * step; let _ = acq(&c, 0, k, PLAIN, 130, TASK_OFF, false); c.release(0, k); }
            assert!(c.nclasses() as usize > NCLASS * 99 / 100, "{} classes", c.nclasses());
            // The first ones came when there was room: they are still found.
            let _ = acq(&c, 0, 0x4000_0000, PLAIN, 130, TASK_OFF, false);
            assert_eq!(c.held_depth(0), 1);
            c.release(0, 0x4000_0000);
            assert_eq!(c.held_depth(0), 0);
            STEPS.with(|s| s.set(0));
            for i in 0..100 { let _ = acq(&c, 0, 0x8000_0000 + i * step, PLAIN, 130, TASK_OFF, true); c.release(0, 0x8000_0000 + i * step); }
            assert!(STEPS.with(|s| s.get()) <= 100 * 128);
        }
    }
}
