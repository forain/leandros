//! Which CPUs share a core, a die, a package and a cache. The kernel collects the tables of the machine; everything here only
//! reads bytes, so a wrong table gives missing files and never a fault. `sysfs` shows what comes out ([`topology`], [`cache`]).
#![cfg_attr(not(test), no_std)]
extern crate alloc;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub mod dt;
pub mod pptt;
pub mod x86;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Data, Instruction, Unified }

/// One cache of a CPU. What the machine does not say is None and has no file, as on Linux.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cache {
    pub level: u8,
    pub kind: Kind,
    /// Bytes.
    pub size: Option<u32>,
    pub line: Option<u32>,
    pub sets: Option<u32>,
    pub ways: Option<u32>,
    pub partitions: Option<u32>,
    pub id: Option<u32>,
    /// Which cache it is: two CPUs with the same level, kind and key share it.
    pub key: u64,
}
impl Cache {
    fn new(level: u8, kind: Kind, key: u64) -> Cache {
        Cache { level, kind, size: None, line: None, sets: None, ways: None, partitions: None, id: None, key }
    }
    fn same(&self, o: &Cache) -> bool { (self.level, self.kind, self.key) == (o.level, o.kind, o.key) }
}

/// Where a CPU is.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Cpu {
    pub package: u32,
    /// None: the architecture has no such level (aarch64).
    pub die: Option<u32>,
    /// None: unknown, shown as -1.
    pub cluster: Option<u32>,
    pub core: u32,
    pub caches: Vec<Cache>,
}
impl Cpu {
    /// A CPU of which nothing is known: a core of its own in the only package.
    pub fn unknown(cpu: usize) -> Cpu { Cpu { core: cpu as u32, ..Cpu::default() } }
}

/// Smallest power of two that is not below `n`, as its exponent.
fn order(n: u32) -> u32 { n.max(1).next_power_of_two().trailing_zeros() }

/// aarch64 without a table: what `CLIDR_EL1` says. The first level belongs to the CPU, all others to all CPUs (Linux
/// `cache_leaves_are_shared` without firmware data); sizes are not known.
pub fn clidr(cpu: usize, clidr: u64) -> Vec<Cache> {
    let mut v = Vec::new();
    for l in 1..=7u8 {
        let key = if l == 1 { cpu as u64 } else { 0 };
        let kinds: &[Kind] = match clidr >> (3 * (l - 1)) & 7 {
            1 => &[Kind::Instruction],
            2 => &[Kind::Data],
            3 => &[Kind::Data, Kind::Instruction],
            4 => &[Kind::Unified],
            _ => break,
        };
        v.extend(kinds.iter().map(|&k| Cache::new(l, k, key)));
    }
    v
}

/// `%*pb` of Linux: hexadecimal, groups of 32 bits, as many digits as `n` CPUs need.
pub fn mask(n: usize, has: impl Fn(usize) -> bool) -> String {
    let mut s = String::new();
    for g in (0..n.div_ceil(32)).rev() {
        let bits = (n - g * 32).min(32);
        let v = (0..bits).filter(|b| has(g * 32 + b)).fold(0u32, |a, b| a | 1 << b);
        s += &format!("{v:0w$x}", w = bits.div_ceil(4));
        if g > 0 { s.push(','); }
    }
    s
}

/// `%*pbl` of Linux: `0-3,8`.
pub fn list(n: usize, has: impl Fn(usize) -> bool) -> String {
    let mut s = String::new();
    let mut i = 0;
    while i < n {
        if !has(i) { i += 1; continue; }
        let first = i;
        while i + 1 < n && has(i + 1) { i += 1; }
        if !s.is_empty() { s.push(','); }
        s += &if first == i { format!("{i}") } else { format!("{first}-{i}") };
        i += 1;
    }
    s
}

/// The files of `cpuN/topology`. Those of the die are left out where there is none.
pub const TOPOLOGY: [&str; 16] = [
    "physical_package_id", "die_id", "cluster_id", "core_id",
    "thread_siblings", "thread_siblings_list", "core_cpus", "core_cpus_list",
    "core_siblings", "core_siblings_list", "package_cpus", "package_cpus_list",
    "die_cpus", "die_cpus_list", "cluster_cpus", "cluster_cpus_list",
];

/// Text of `cpu<i>/topology/<name>` with the new line; None: there is no such file.
pub fn topology(cpus: &[Cpu], i: usize, name: &str) -> Option<String> {
    let c = cpus.get(i)?;
    let id = |v: Option<u32>| v.map_or(String::from("-1"), |v| format!("{v}"));
    let (base, as_list) = match name.strip_suffix("_list") { Some(b) => (b, true), None => (name, false) };
    let set = |has: &dyn Fn(&Cpu) -> bool| if as_list { list(cpus.len(), |k| has(&cpus[k])) } else { mask(cpus.len(), |k| has(&cpus[k])) };
    let package = |o: &Cpu| o.package == c.package;
    let cluster = |o: &Cpu| package(o) && o.die == c.die && o.cluster == c.cluster;
    let core = |o: &Cpu| cluster(o) && o.core == c.core;
    let s = match base {
        "physical_package_id" if !as_list => format!("{}", c.package),
        "die_id" if !as_list => format!("{}", c.die?),
        "cluster_id" if !as_list => id(c.cluster),
        "core_id" if !as_list => format!("{}", c.core),
        "thread_siblings" | "core_cpus" => set(&core),
        "core_siblings" | "package_cpus" => set(&package),
        "die_cpus" => { c.die?; set(&|o| package(o) && o.die == c.die) }
        // Unknown cluster: the CPU's core, as Linux.
        "cluster_cpus" => if c.cluster.is_some() { set(&cluster) } else { set(&core) },
        _ => return None,
    };
    Some(s + "\n")
}

/// The files of `cpuN/cache/indexM`.
pub const CACHE: [&str; 10] = [
    "level", "type", "size", "coherency_line_size", "number_of_sets", "ways_of_associativity", "physical_line_partition", "id",
    "shared_cpu_map", "shared_cpu_list",
];

/// Text of `cpu<i>/cache/index<k>/<name>` with the new line; None: there is no such file.
pub fn cache(cpus: &[Cpu], i: usize, k: usize, name: &str) -> Option<String> {
    let c = cpus.get(i)?.caches.get(k)?;
    let shares = |o: usize| cpus[o].caches.iter().any(|x| x.same(c));
    let s = match name {
        "level" => format!("{}", c.level),
        "type" => String::from(match c.kind { Kind::Data => "Data", Kind::Instruction => "Instruction", Kind::Unified => "Unified" }),
        "size" => format!("{}K", c.size? >> 10),
        "coherency_line_size" => format!("{}", c.line?),
        "number_of_sets" => format!("{}", c.sets?),
        "ways_of_associativity" => format!("{}", c.ways?),
        "physical_line_partition" => format!("{}", c.partitions?),
        "id" => format!("{}", c.id?),
        "shared_cpu_map" => mask(cpus.len(), shares),
        "shared_cpu_list" => list(cpus.len(), shares),
        _ => return None,
    };
    Some(s + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_and_lists_as_linux_prints_them() {
        assert_eq!(mask(1, |_| true), "1");
        assert_eq!(mask(12, |i| i < 4), "00f");
        assert_eq!(mask(32, |i| i == 31), "80000000");
        assert_eq!(mask(33, |i| i == 0 || i == 32), "1,00000001");
        assert_eq!(mask(40, |_| true), "ff,ffffffff");
        assert_eq!(list(12, |i| i < 4 || i == 8 || i > 9), "0-3,8,10-11");
        assert_eq!(list(4, |_| false), "");
        assert_eq!(list(1, |_| true), "0");
    }

    #[test]
    fn nothing_known() {
        let c: Vec<Cpu> = (0..4).map(Cpu::unknown).collect();
        let t = |n| topology(&c, 2, n);
        assert_eq!(t("core_id").unwrap(), "2\n");
        assert_eq!(t("cluster_id").unwrap(), "-1\n");
        assert_eq!(t("thread_siblings_list").unwrap(), "2\n");
        assert_eq!(t("cluster_cpus_list").unwrap(), "2\n");
        assert_eq!(t("package_cpus").unwrap(), "f\n");
        assert_eq!((t("die_id"), t("die_cpus"), t("core_id_list"), t("nonsense"), topology(&c, 4, "core_id")), (None, None, None, None, None));
        assert_eq!(cache(&c, 0, 0, "level"), None);
    }

    #[test]
    fn caches_from_clidr() {
        // L1 data and instruction, L2 and L3 unified.
        let c: Vec<Cpu> = (0..2).map(|i| Cpu { caches: clidr(i, 0b100_100_011), ..Cpu::unknown(i) }).collect();
        assert_eq!(c[0].caches.len(), 4);
        assert_eq!(cache(&c, 1, 0, "type").unwrap(), "Data\n");
        assert_eq!(cache(&c, 1, 1, "shared_cpu_list").unwrap(), "1\n");
        assert_eq!(cache(&c, 1, 3, "shared_cpu_list").unwrap(), "0-1\n");
        assert_eq!(cache(&c, 1, 3, "level").unwrap(), "3\n");
        assert_eq!(cache(&c, 1, 3, "size"), None);
        assert!(clidr(0, 0).is_empty());
    }
}
