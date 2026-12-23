//! `devices/system/cpu` (the CPUs, their topology and caches) and `devices/system/node` (the memory: one node with every CPU).
//! The kernel gives what it knows about the CPUs with [`set`] before the tree is mounted; `cputopo` makes the texts.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use cputopo::Cpu;
use fscore::synth::{DirProvider, Show, Spec, Synth};
use crate::tree::provide;

static CPUS: spin::Once<Vec<Cpu>> = spin::Once::new();
pub fn set(v: Vec<Cpu>) { CPUS.call_once(|| v); }
/// The CPUs as the kernel described them; empty: nobody did.
fn cpus() -> &'static [Cpu] { CPUS.get().map_or(&[], |v| &v[..]) }
fn count() -> usize { sched::active_cpu_count().max(1) }

fn all(as_list: bool) -> String {
    let n = count();
    if as_list { cputopo::list(n, |_| true) + "\n" } else { cputopo::mask(n, |_| true) + "\n" }
}
/// `n` of `<what>n`, written as the kernel writes it.
fn number(name: &[u8], what: &str) -> Option<usize> {
    let d = core::str::from_utf8(name).ok()?.strip_prefix(what)?;
    if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) || (d.len() > 1 && d.starts_with('0')) { return None; }
    d.parse().ok()
}
fn dir(p: impl DirProvider + 'static) -> Spec { Spec::dir_with(Arc::new(p)) }

/// `devices/system/cpu`.
struct System;
const FILES: [&str; 6] = ["present", "possible", "online", "offline", "isolated", "kernel_max"];
impl System {
    fn file(name: &str) -> Option<Spec> {
        Some(Spec::text(&match name {
            "present" | "possible" | "online" => all(true),
            "offline" | "isolated" => "\n".into(),
            "kernel_max" => format!("{}\n", count() - 1),
            _ => return None,
        }))
    }
}
impl DirProvider for System {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        if let Some(i) = number(name, "cpu") { return (i < count()).then(|| dir(One(i))); }
        Self::file(core::str::from_utf8(name).ok()?)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        if let Some(f) = FILES.get(idx) { return Some((f.as_bytes().to_vec(), Self::file(f)?)); }
        let i = idx - FILES.len();
        (i < count()).then(|| (format!("cpu{i}").into_bytes(), dir(One(i))))
    }
}

/// `cpu<n>`.
struct One(usize);
impl DirProvider for One {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let c = cpus().get(self.0);
        match name {
            // CPU 0 cannot be switched off and has no such file.
            b"online" if self.0 > 0 => Some(Spec::text("1\n")),
            b"node0" => Some(Spec::link(b"../../node/node0")),
            b"topology" if c.is_some() => Some(dir(Topology(self.0))),
            b"cache" if c.is_some_and(|c| !c.caches.is_empty()) => Some(dir(Caches(self.0))),
            _ => None,
        }
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        [&b"online"[..], b"topology", b"cache", b"node0"].iter().filter_map(|n| Some((n.to_vec(), self.lookup(n)?))).nth(idx)
    }
}

struct Topology(usize);
impl DirProvider for Topology {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        cputopo::topology(cpus(), self.0, core::str::from_utf8(name).ok()?).map(|t| Spec::text(&t))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        cputopo::TOPOLOGY.iter().filter_map(|n| Some((n.as_bytes().to_vec(), self.lookup(n.as_bytes())?))).nth(idx)
    }
}

struct Caches(usize);
impl DirProvider for Caches {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let k = number(name, "index")?;
        (k < cpus().get(self.0)?.caches.len()).then(|| dir(Index(self.0, k)))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let n = format!("index{idx}").into_bytes();
        let s = self.lookup(&n)?;
        Some((n, s))
    }
}

/// `cpu<n>/cache/index<k>`.
struct Index(usize, usize);
impl DirProvider for Index {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        cputopo::cache(cpus(), self.0, self.1, core::str::from_utf8(name).ok()?).map(|t| Spec::text(&t))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        cputopo::CACHE.iter().filter_map(|n| Some((n.as_bytes().to_vec(), self.lookup(n.as_bytes())?))).nth(idx)
    }
}

/// `devices/system/node/node0`.
struct Node0;
impl DirProvider for Node0 {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        Some(match name {
            b"cpulist" => Spec::text(&all(true)),
            b"cpumap" => Spec::text(&all(false)),
            b"distance" => Spec::text("10\n"),
            b"meminfo" => { let show: Show = Arc::new(meminfo); Spec::attr(show) }
            _ => { let i = number(name, "cpu").filter(|&i| i < count())?; Spec::link(format!("../../cpu/cpu{i}").as_bytes()) }
        })
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        const F: [&str; 4] = ["cpulist", "cpumap", "distance", "meminfo"];
        let n = match F.get(idx) { Some(f) => String::from(*f), None => format!("cpu{}", idx - F.len()) }.into_bytes();
        let s = self.lookup(&n)?;
        Some((n, s))
    }
}

fn meminfo(o: &mut Vec<u8>) {
    let (total, free) = (mm::buddy::total_pages() as u64 * 4, mm::buddy::free_pages() as u64 * 4);
    let used = total.saturating_sub(free);
    for (name, kb) in [("MemTotal:", total), ("MemFree:", free), ("MemUsed:", used),
                       ("Dirty:", mm::pagecache::dirty_pages() as u64 * 4), ("FilePages:", (mm::pagecache::cached_pages() as u64 * 4).min(used))] {
        o.extend_from_slice(format!("Node 0 {name:<15}{kb:>8} kB\n").as_bytes());
    }
}

/// A setting of the transparent huge pages. There are none here, so the only choice that can be made is `never`.
fn never(all: &'static str) -> Spec {
    let show: Show = Arc::new(move |o: &mut Vec<u8>| o.extend_from_slice(all.as_bytes()));
    let store: fscore::synth::Store = Arc::new(|d: &[u8], cx: &fscore::Cx| {
        if !(cx.userns == 0 && cx.caps & (1u64 << 1) != 0) { return Err(fscore::EACCES); } // CAP_DAC_OVERRIDE
        if d.strip_suffix(b"\n").unwrap_or(d) == b"never" { Ok(d.len()) } else { Err(fscore::EINVAL) }
    });
    Spec::attr_rw(show, store)
}

pub fn build(s: &Arc<Synth>) {
    provide(s, "devices/system/cpu", Arc::new(System));
    for (f, t) in [("possible", "0\n"), ("online", "0\n"), ("has_cpu", "0\n"), ("has_memory", "0\n"), ("has_normal_memory", "0\n")] {
        let _ = s.add_path(&format!("devices/system/node/{f}"), Spec::text(t));
    }
    provide(s, "devices/system/node/node0", Arc::new(Node0));
    let thp = |f: &str| format!("kernel/mm/transparent_hugepage/{f}");
    let _ = s.add_path(&thp("enabled"), never("always madvise [never]\n"));
    let _ = s.add_path(&thp("defrag"), never("always defer defer+madvise madvise [never]\n"));
    let _ = s.add_path(&thp("shmem_enabled"), never("always within_size advise [never] deny force\n"));
}
