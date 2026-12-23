//! `vfast`: a per-CPU memo of the ROUTING decision of a plain `stat` (lane vfaststat, docs/design vfspath.md layer C).
//!
//! Key: the normalised namespace path. Value: the mount port, its `Serve`, the volume-relative path, `st_dev` and
//! whether an ENOENT from this mount is definitive. The file state is NOT cached here: a hit asks the `Serve`'s own
//! per-CPU path cache (`Serve::stat_peek`), which already invalidates on every attribute / namespace change.
//!
//! Validity: an entry is good while `VFAST_GEN` is the value read BEFORE the slow path routed the call. Every writer of
//! a routing input bumps it (`Registry::publish`, `Serve::{register,set_prefix,set_ro,set_owner_only,set_direct}`,
//! alias table, pivot_root, devtmpfs on, nested tmpfs mounts, initrd). `purge_port` runs before a `Serve` is
//! unregistered and waits out every hit in flight (a hit holds its CPU's busy flag across the peek, which touches no
//! user memory and never blocks), so no hit uses a dead `Serve`.
//!
//! Knob `vfs.fast`: 0 off (default), 1 on, 2 verify (the kernel runs the general path on every hit and compares).
#[cfg(feature = "kernel")]
use core::{cell::UnsafeCell, sync::atomic::{AtomicBool, Ordering::Release}};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::{Acquire, Relaxed, SeqCst}};

#[cfg(feature = "kernel")]
use crate::serve::{Host, Serve};

static VFAST_GEN: AtomicU64 = AtomicU64::new(1);
static MODE: AtomicU8 = AtomicU8::new(0);
static MISMATCH: AtomicU64 = AtomicU64::new(0);
/// Fills and fills of a definitive negative (slow path), peeks that found no path-cache entry (hit path): diagnostics.
pub static NOTES: AtomicU64 = AtomicU64::new(0);
pub static NOTES_NEG: AtomicU64 = AtomicU64::new(0);
pub static PEEK_NOPC: AtomicU64 = AtomicU64::new(0);

#[inline] pub fn mode() -> u8 { MODE.load(Relaxed) }
pub fn set_mode(m: u8) { MODE.store(m.min(2), Relaxed); }
#[inline] pub fn gen() -> u64 { VFAST_GEN.load(Acquire) }
/// A routing input changed.
#[inline] pub fn bump() { VFAST_GEN.fetch_add(1, SeqCst); }
/// Count one verify mismatch; returns the count before.
pub fn note_mismatch() -> u64 { MISMATCH.fetch_add(1, Relaxed) }

#[cfg(feature = "kernel")]
mod tab {
    use super::*;
    pub const NS_MAX: usize = 96;
    pub const REL_MAX: usize = 63;
    const CPUS: usize = 16;
    const WAYS: usize = 64;

    #[derive(Clone, Copy)]
    struct VEnt {
        gen: u64, h: u64, nlen: u8, ns: [u8; NS_MAX], rlen: u8, rel: [u8; REL_MAX],
        port: u32, serve: *const Serve, dev: u64, neg_def: bool, used: bool,
    }
    const EMPTY: VEnt = VEnt { gen: 0, h: 0, nlen: 0, ns: [0; NS_MAX], rlen: 0, rel: [0; REL_MAX], port: 0, serve: core::ptr::null(), dev: 0, neg_def: false, used: false };

    #[repr(align(128))]
    struct Cpu { busy: AtomicBool, hit: AtomicU64, miss: AtomicU64, e: UnsafeCell<[VEnt; WAYS]> }
    unsafe impl Sync for Cpu {}
    static TAB: [Cpu; CPUS] = [const { Cpu { busy: AtomicBool::new(false), hit: AtomicU64::new(0), miss: AtomicU64::new(0), e: UnsafeCell::new([EMPTY; WAYS]) } }; CPUS];

    fn hash(ns: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in ns { h ^= b as u64; h = h.wrapping_mul(0x0000_0100_0000_01B3); }
        h ^ (h >> 29)
    }
    #[inline] fn cpu() -> &'static Cpu { &TAB[crate::registry::rd_cpu() % CPUS] }
    #[inline] fn take(c: &Cpu) -> bool { c.busy.compare_exchange(false, true, Acquire, Relaxed).is_ok() }

    /// Remember the routing of `ns` (called from the slow path after it answered through `serve` for the plain route).
    /// `g0` is the generation read before the slow path routed.
    pub fn note(ns: &[u8], g0: u64, port: u32, serve: *const Serve, rel: &[u8], dev: u64, neg_def: bool) {
        if mode() == 0 || ns.len() > NS_MAX || rel.is_empty() || rel.len() > REL_MAX || g0 != gen() { return; }
        NOTES.fetch_add(1, Relaxed); if neg_def { NOTES_NEG.fetch_add(1, Relaxed); }
        let c = cpu();
        if !take(c) { return; }
        // A bump (unregister) between the first check and the busy flag: the purge may already have passed this CPU.
        if g0 != gen() { c.busy.store(false, Release); return; }
        let tab = unsafe { &mut *c.e.get() };
        let h = hash(ns);
        let base = (h as usize % (WAYS / 2)) * 2;
        let cur = gen();
        let same = |e: &VEnt| e.used && e.h == h && &e.ns[..e.nlen as usize] == ns;
        let way = if same(&tab[base]) { 0 } else if same(&tab[base + 1]) { 1 }
            else if !tab[base].used || tab[base].gen != cur { 0 } else if !tab[base + 1].used || tab[base + 1].gen != cur { 1 } else { (h >> 40) as usize & 1 };
        let e = &mut tab[base + way];
        e.gen = g0; e.h = h; e.nlen = ns.len() as u8; e.ns[..ns.len()].copy_from_slice(ns);
        e.rlen = rel.len() as u8; e.rel[..rel.len()].copy_from_slice(rel);
        e.port = port; e.serve = serve; e.dev = dev; e.neg_def = neg_def; e.used = true;
        c.busy.store(false, Release);
    }

    /// A hit: `(value of the peek, st_dev, ENOENT definitive)`. `None`: no usable entry or the Serve could not answer from
    /// its path cache (the caller runs the slow path).
    pub fn lookup(host: &dyn Host, ns: &[u8], out: u64) -> Option<(i64, u64, bool)> {
        if mode() == 0 || ns.len() > NS_MAX { return None; }
        let c = cpu();
        if !take(c) { return None; }
        let g = gen();
        let h = hash(ns);
        let base = (h as usize % (WAYS / 2)) * 2;
        let tab = unsafe { &*c.e.get() };
        let mut res = None;
        for w in 0..2 {
            let e = &tab[base + w];
            if e.used && e.h == h && e.gen == g && &e.ns[..e.nlen as usize] == ns {
                // Held across the peek: purge_port waits for this flag before a Serve is dropped.
                res = unsafe { &*e.serve }.stat_peek(host, &e.rel[..e.rlen as usize], out).map(|v| (v, e.dev, e.neg_def));
                break;
            }
        }
        if res.is_some() { c.hit.store(c.hit.load(Relaxed) + 1, Relaxed); } else { c.miss.store(c.miss.load(Relaxed) + 1, Relaxed); }
        c.busy.store(false, Release);
        res
    }

    #[inline] fn relax() {
        #[cfg(feature = "kstore")]
        sched::yield_now("vfast purge");
        #[cfg(not(feature = "kstore"))]
        core::hint::spin_loop();
    }

    /// Drop every entry of `port` and wait out the hits that may be using its Serve.
    pub fn purge_port(port: u32) {
        for c in TAB.iter() {
            let mut n = 0u32;
            while !take(c) {
                n += 1;
                // The holder may be preempted: give the CPU away after a short spin.
                if n < 200 { core::hint::spin_loop(); } else { relax(); }
            }
            let tab = unsafe { &mut *c.e.get() };
            for e in tab.iter_mut() { if e.used && e.port == port { e.used = false; e.serve = core::ptr::null(); } }
            c.busy.store(false, Release);
        }
        for c in DTAB.iter() {
            let mut n = 0u32;
            while c.busy.compare_exchange(false, true, Acquire, Relaxed).is_err() {
                n += 1;
                if n < 200 { core::hint::spin_loop(); } else { relax(); }
            }
            // SAFETY: the busy flag is held.
            let e = unsafe { &mut *c.e.get() };
            if e.0 == port { *e = (0, core::ptr::null()); }
            c.busy.store(false, Release);
        }
    }

    // ── /dev ──
    // The `Serve` of /dev, one pointer per CPU, so that an open of /dev/null and the like touches no lock that CPUs share.
    // Kept alive as the entries above are: a user holds the flag, and `purge_port` waits for it before the `Serve` is dropped.
    // Not tied to `vfs.fast`: nothing about the route is remembered here, the caller names the port on each call.
    #[repr(align(128))]
    struct DCpu { busy: AtomicBool, e: UnsafeCell<(u32, *const Serve)> }
    unsafe impl Sync for DCpu {}
    static DTAB: [DCpu; CPUS] = [const { DCpu { busy: AtomicBool::new(false), e: UnsafeCell::new((0, core::ptr::null())) } }; CPUS];

    /// `sv` is registered for `port`; `g0` is the generation read before it was looked up.
    pub fn dev_note(g0: u64, port: u32, sv: &Serve) {
        let c = &DTAB[crate::registry::rd_cpu() % CPUS];
        if c.busy.compare_exchange(false, true, Acquire, Relaxed).is_err() { return; }
        // Unregistered meanwhile: the purge may already have passed this CPU.
        // SAFETY: the busy flag is held.
        if g0 == gen() { unsafe { *c.e.get() = (port, sv as *const Serve); } }
        c.busy.store(false, Release);
    }
    /// [`Serve::open_dev_peek`] on the `/dev` mount `port`, if this CPU has it.
    pub fn dev_open(host: &dyn Host, port: u32, full: &[u8], flags: u64) -> Option<(i64, crate::serve::DevNode)> {
        let c = &DTAB[crate::registry::rd_cpu() % CPUS];
        if c.busy.compare_exchange(false, true, Acquire, Relaxed).is_err() { return None; }
        // SAFETY: the busy flag is held, and `purge_port` takes it before the `Serve` goes.
        let (p, sv) = unsafe { *c.e.get() };
        let r = if p == port && !sv.is_null() { unsafe { &*sv }.open_dev_peek(host, full, flags) } else { None };
        c.busy.store(false, Release);
        r
    }

    // ── open(2) ──
    // Same key and validity as above, but only the way to the mount is kept: the backing path, the port and the ns-0 mount id. An
    // open may sleep in the file system, so nothing is called with the busy flag held and no `Serve` pointer is kept: the
    // caller looks the port up again, and `purge_port` has nothing to do here.
    #[derive(Clone, Copy)]
    struct OEnt { gen: u64, h: u64, nlen: u8, blen: u8, ns: [u8; NS_MAX], back: [u8; NS_MAX], port: u32, mnt: Option<u32> }
    const O_EMPTY: OEnt = OEnt { gen: 0, h: 0, nlen: 0, blen: 0, ns: [0; NS_MAX], back: [0; NS_MAX], port: 0, mnt: None };
    const O_ENTS: usize = 32;
    #[repr(align(128))]
    struct OCpu { busy: AtomicBool, hit: AtomicU64, e: UnsafeCell<[OEnt; O_ENTS]> }
    unsafe impl Sync for OCpu {}
    static OTAB: [OCpu; CPUS] = [const { OCpu { busy: AtomicBool::new(false), hit: AtomicU64::new(0), e: UnsafeCell::new([O_EMPTY; O_ENTS]) } }; CPUS];

    /// What an open of a remembered path needs. The backing path is in the caller's buffer.
    pub struct OpenRoute { pub len: usize, pub port: u32, pub mnt: Option<u32> }

    /// An open of `ns` by the plain route worked: `back` is its backing path, `mnt` the ns-0 mount it lies in. `g0`: the
    /// generation read before `ns` was translated.
    pub fn open_note(ns: &[u8], g0: u64, port: u32, back: &[u8], mnt: Option<u32>) {
        if mode() == 0 || ns.is_empty() || ns.len() > NS_MAX || back.len() > NS_MAX || g0 != gen() { return; }
        let c = &OTAB[crate::registry::rd_cpu() % CPUS];
        if c.busy.compare_exchange(false, true, Acquire, Relaxed).is_err() { return; }
        let h = hash(ns);
        // SAFETY: the busy flag is held.
        let e = &mut unsafe { &mut *c.e.get() }[h as usize % O_ENTS];
        e.gen = g0; e.h = h; e.port = port; e.mnt = mnt;
        e.nlen = ns.len() as u8; e.ns[..ns.len()].copy_from_slice(ns);
        // Length 0: the backing path is the path itself.
        e.blen = if back == ns { 0 } else { back.len() as u8 };
        e.back[..e.blen as usize].copy_from_slice(&back[..e.blen as usize]);
        c.busy.store(false, Release);
    }

    /// The remembered route of `ns`, its backing path in `back`. None: take the general way.
    pub fn open_lookup(ns: &[u8], back: &mut [u8; NS_MAX]) -> Option<OpenRoute> {
        if mode() == 0 || ns.is_empty() || ns.len() > NS_MAX { return None; }
        let c = &OTAB[crate::registry::rd_cpu() % CPUS];
        let h = hash(ns);
        if c.busy.compare_exchange(false, true, Acquire, Relaxed).is_err() { return None; }
        // SAFETY: the busy flag is held.
        let e = &unsafe { &*c.e.get() }[h as usize % O_ENTS];
        let r = if e.h == h && e.gen == gen() && &e.ns[..e.nlen as usize] == ns {
            let b: &[u8] = if e.blen == 0 { ns } else { &e.back[..e.blen as usize] };
            back[..b.len()].copy_from_slice(b);
            c.hit.store(c.hit.load(Relaxed) + 1, Relaxed);
            Some(OpenRoute { len: b.len(), port: e.port, mnt: e.mnt })
        } else { None };
        c.busy.store(false, Release);
        r
    }
    pub fn open_hits() -> u64 { OTAB.iter().map(|c| c.hit.load(Relaxed)).sum() }

    pub fn counts() -> (u64, u64) {
        TAB.iter().fold((0, 0), |a, c| (a.0 + c.hit.load(Relaxed), a.1 + c.miss.load(Relaxed)))
    }
}
#[cfg(feature = "kernel")]
pub use tab::{counts, dev_note, dev_open, lookup, note, open_hits, open_lookup, open_note, purge_port, NS_MAX};
#[cfg(not(feature = "kernel"))]
pub fn purge_port(_port: u32) {}

/// (mode, hits, misses, verify mismatches) for `/proc/lockstat`.
#[cfg(feature = "kernel")]
pub fn stats() -> (u8, u64, u64, u64) { let (h, m) = counts(); (mode(), h, m, MISMATCH.load(Relaxed)) }
/// (fills, negative fills, peeks without a path-cache entry).
pub fn dbg() -> (u64, u64, u64) { (NOTES.load(Relaxed), NOTES_NEG.load(Relaxed), PEEK_NOPC.load(Relaxed)) }

#[cfg(all(test, feature = "kernel", not(feature = "kstore")))]
mod tests {
    use super::*;

    /// A remembered open route is the one that was noted, for exactly its path, until a routing input changes.
    #[test]
    fn open_routes() {
        let mut b = [0u8; NS_MAX];
        let mut get = |p: &[u8]| { let r = open_lookup(p, &mut b)?; Some((b[..r.len].to_vec(), r.port, r.mnt)) };
        open_note(b"/home/a", gen(), 7, b"/home/a", None);
        assert_eq!(get(b"/home/a"), None, "knob off");
        set_mode(1);
        // The generation is one for the process, and other tests move it: a round during which it moved says nothing.
        let mut rounds = 0;
        loop {
            let g = gen();
            open_note(b"/home/a", g, 7, b"/home/a", None);
            open_note(b"/mnt/t/f", g, 9, b"/.leandros-sb/tmpfs/3/f", Some(70000));
            let r = (get(b"/home/a"), get(b"/mnt/t/f"));
            if gen() != g { rounds += 1; assert!(rounds < 100_000); continue; }
            assert_eq!(r.0, Some((b"/home/a".to_vec(), 7, None)));
            assert_eq!(r.1, Some((b"/.leandros-sb/tmpfs/3/f".to_vec(), 9, Some(70000))));
            break;
        }
        let g = gen();
        assert_eq!(get(b"/home/ab"), None);
        // Too long to keep: not an error, and not cut.
        let long = [b'x'; NS_MAX + 1];
        open_note(&long, g, 7, &long, None);
        assert_eq!(get(&long), None);
        open_note(b"/s", g, 7, &long, None);
        assert_eq!(get(b"/s"), None);
        bump();
        assert_eq!(get(b"/home/a"), None);
        // An open that was routed before the change must not come back after it.
        open_note(b"/home/a", g, 7, b"/home/a", None);
        assert_eq!(get(b"/home/a"), None);
        set_mode(0);
    }
}
