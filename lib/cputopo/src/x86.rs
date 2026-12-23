//! CPUID. The leaves describe the CPU that runs the instruction (the core types of one machine differ), so each CPU reads its own.
use super::*;

/// What one CPU said about itself.
#[derive(Clone, Copy, Debug)]
pub struct Raw {
    pub apic: u32,
    /// APIC id bits below the core, the die and the package.
    smt: u8,
    die: u8,
    package: u8,
    /// EAX, EBX and ECX of the cache leaves; EAX 0 ends them.
    caches: [[u32; 3]; 8],
}
impl Raw {
    pub const NONE: Raw = Raw { apic: 0, smt: 0, die: 0, package: 0, caches: [[0; 3]; 8] };

    /// `cpuid(leaf, subleaf)` answers EAX, EBX, ECX, EDX on the CPU with the id `apic`.
    pub fn read(apic: u32, cpuid: impl Fn(u32, u32) -> [u32; 4]) -> Raw {
        let (max, ext) = (cpuid(0, 0)[0], cpuid(0x8000_0000, 0)[0]);
        let ext = if ext >> 16 == 0x8000 { ext } else { 0 };
        let amd = ext >= 0x8000_0001 && [0x6874_7541, 0x6f67_7948].contains(&cpuid(0, 0)[1]); // Auth, Hygo
        let mut r = Raw { apic, ..Raw::NONE };
        let leaf = [0x1f, 0xb].into_iter().find(|&l| max >= l && cpuid(l, 0)[1] != 0);
        if let Some(leaf) = leaf {
            let mut die = None;
            for sub in 0..8 {
                let v = cpuid(leaf, sub);
                let (kind, shift) = (v[2] >> 8 & 0xff, (v[0] & 0x1f) as u8);
                if kind == 0 { break; }
                if kind == 1 { r.smt = shift; }
                if kind == 5 { die = Some(r.package); } // the shift of the level below leads to the die
                r.package = shift.max(r.package);
            }
            r.die = die.unwrap_or(r.package);
        } else {
            let one = cpuid(1, 0);
            let logical = if one[3] & 1 << 28 != 0 { one[1] >> 16 & 0xff } else { 1 };
            r.package = order(logical) as u8;
            if amd {
                let c = if ext >= 0x8000_0008 { cpuid(0x8000_0008, 0)[2] } else { 0 };
                r.package = match c >> 12 & 15 { 0 => order((c & 0xff) + 1), n => n } as u8;
            } else if max >= 4 {
                r.smt = r.package.saturating_sub(order((cpuid(4, 0)[0] >> 26) + 1) as u8);
            }
            r.die = r.package;
        }
        let leaf = if amd { if ext >= 0x8000_001d && cpuid(0x8000_0001, 0)[2] & 1 << 22 != 0 { 0x8000_001d } else { return r } }
                   else if max >= 4 { 4 } else { return r };
        for (sub, c) in r.caches.iter_mut().enumerate() {
            let v = cpuid(leaf, sub as u32);
            if v[0] & 0x1f == 0 { break; }
            *c = [v[0], v[1], v[2]];
        }
        r
    }

    pub fn cpu(&self) -> Cpu {
        let from = |bits: u32| self.apic.checked_shr(bits).unwrap_or(0);
        let below = |bits: u8, of: u8| from(bits as u32) & (1u32.checked_shl(of.saturating_sub(bits) as u32).unwrap_or(0)).wrapping_sub(1);
        let mut caches = Vec::new();
        for c in self.caches.iter().take_while(|c| c[0] != 0) {
            let kind = match c[0] & 0x1f { 1 => Kind::Data, 2 => Kind::Instruction, 3 => Kind::Unified, _ => continue };
            let (line, partitions, ways, sets) = ((c[1] & 0xfff) + 1, (c[1] >> 12 & 0x3ff) + 1, (c[1] >> 22) + 1, c[2].saturating_add(1));
            let id = from(order((c[0] >> 14 & 0xfff) + 1));
            caches.push(Cache {
                level: (c[0] >> 5 & 7) as u8, kind, line: Some(line), partitions: Some(partitions), ways: Some(ways), sets: Some(sets),
                size: Some(line.saturating_mul(partitions).saturating_mul(ways).saturating_mul(sets)), id: Some(id), key: id as u64,
            });
        }
        // The cluster is what shares the second level, as on Linux.
        let cluster = caches.iter().find(|c| c.level == 2).and_then(|c| c.id);
        Cpu { package: from(self.package as u32), die: Some(below(self.die, self.package)), cluster, core: below(self.smt, self.package), caches }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTEL: u32 = 0x756e_6547;
    const AMD: u32 = 0x6874_7541;
    fn c(kind: u32, level: u32, share: u32, line: u32, ways: u32, sets: u32) -> [u32; 4] {
        [kind | level << 5 | (share - 1) << 14, line - 1 | (ways - 1) << 22, sets - 1, 0]
    }
    fn cpus(apics: &[u32], id: impl Fn(u32, u32) -> [u32; 4]) -> Vec<Cpu> { apics.iter().map(|&a| Raw::read(a, &id).cpu()).collect() }

    /// Two packages, two cores each, two threads each.
    #[test]
    fn threads_cores_and_packages() {
        let id = |l: u32, s: u32| match (l, s) {
            (0, _) => [0x16, INTEL, 0, 0],
            (4, 0) => c(1, 1, 2, 64, 8, 64),
            (4, 1) => c(2, 1, 2, 64, 8, 64),
            (4, 2) => c(3, 2, 2, 64, 4, 1024),
            (4, 3) => c(3, 3, 16, 64, 16, 8192),
            (0xb, 0) => [1, 2, 0x100, 0],
            (0xb, 1) => [4, 4, 0x201, 0],
            _ => [0; 4],
        };
        let v = cpus(&[0, 1, 2, 3, 16, 17, 18, 19], id);
        let t = |i, n| topology(&v, i, n).unwrap();
        assert_eq!((t(5, "physical_package_id"), t(5, "core_id"), t(6, "core_id")), ("1\n".into(), "0\n".into(), "1\n".into()));
        assert_eq!((t(5, "thread_siblings"), t(5, "thread_siblings_list")), ("30\n".into(), "4-5\n".into()));
        assert_eq!((t(5, "core_siblings_list"), t(5, "die_id"), t(5, "die_cpus_list")), ("4-7\n".into(), "0\n".into(), "4-7\n".into()));
        let k = |i, x, n| cache(&v, i, x, n).unwrap();
        assert_eq!((k(0, 0, "size"), k(0, 2, "size"), k(0, 3, "size")), ("32K\n".into(), "256K\n".into(), "8192K\n".into()));
        assert_eq!((k(6, 2, "shared_cpu_list"), k(6, 3, "shared_cpu_list"), k(6, 3, "id")), ("6-7\n".into(), "4-7\n".into(), "1\n".into()));
        assert_eq!((k(0, 0, "ways_of_associativity"), k(0, 0, "number_of_sets"), k(0, 0, "coherency_line_size")), ("8\n".into(), "64\n".into(), "64\n".into()));
        assert_eq!((k(0, 1, "type"), k(0, 3, "level"), cache(&v, 0, 4, "level")), ("Instruction\n".into(), "3\n".into(), None));
    }

    /// Leaf 0x1f with a die level.
    #[test]
    fn dies() {
        let id = |l: u32, s: u32| match (l, s) {
            (0, _) => [0x1f, INTEL, 0, 0],
            (0x1f, 0) => [1, 2, 0x100, 0],
            (0x1f, 1) => [3, 8, 0x201, 0],
            (0x1f, 2) => [5, 16, 0x502, 0],
            _ => [0; 4],
        };
        let v = cpus(&[0, 8, 9, 32], id);
        assert_eq!(v.iter().map(|c| (c.package, c.die.unwrap(), c.core)).collect::<Vec<_>>(), [(0, 0, 0), (0, 1, 4), (0, 1, 4), (1, 0, 0)]);
        assert_eq!(topology(&v, 1, "die_cpus_list").unwrap(), "1-2\n");
        assert_eq!(topology(&v, 1, "package_cpus_list").unwrap(), "0-2\n");
    }

    /// AMD's cache leaf is another one; its third level is shared by a part of the package.
    #[test]
    fn amd_caches() {
        let id = |l: u32, s: u32| match (l, s) {
            (0, _) => [0x10, AMD, 0, 0],
            (0x8000_0000, _) => [0x8000_0020, 0, 0, 0],
            (0x8000_0001, _) => [0, 0, 1 << 22, 0],
            (0x8000_001d, 0) => c(1, 1, 1, 64, 8, 64),
            (0x8000_001d, 1) => c(3, 3, 4, 64, 16, 16384),
            (0xb, 0) => [0, 1, 0x100, 0],
            (0xb, 1) => [4, 8, 0x201, 0],
            _ => [0; 4],
        };
        let v = cpus(&(0..8).collect::<Vec<_>>(), id);
        assert_eq!(cache(&v, 5, 1, "shared_cpu_list").unwrap(), "4-7\n");
        assert_eq!(topology(&v, 5, "package_cpus_list").unwrap(), "0-7\n");
        assert_eq!(topology(&v, 5, "thread_siblings_list").unwrap(), "5\n");
    }

    /// No extended topology leaf: the counts of leaves 1 and 4. And a CPU that says nothing at all.
    #[test]
    fn old_cpus() {
        let id = |l: u32, s: u32| match (l, s) {
            (0, _) => [4, INTEL, 0, 0],
            (1, _) => [0, 4 << 16, 0, 1 << 28],
            (4, 0) => { let mut v = c(1, 1, 2, 64, 8, 64); v[0] |= 1 << 26; v }
            _ => [0; 4],
        };
        let v = cpus(&[0, 1, 2, 3, 4], id);
        assert_eq!(topology(&v, 1, "thread_siblings_list").unwrap(), "0-1\n");
        assert_eq!(topology(&v, 1, "package_cpus_list").unwrap(), "0-3\n");
        let v = cpus(&[0, 1], |_, _| [0; 4]);
        assert_eq!(topology(&v, 1, "package_cpus_list").unwrap(), "1\n");
        // Every answer all ones: nothing may panic.
        for c in cpus(&[u32::MAX, 0], |_, _| [u32::MAX; 4]) { let _ = c; }
    }
}
