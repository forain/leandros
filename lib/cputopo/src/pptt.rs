//! ACPI's Processor Properties Topology Table (aarch64 machines with ACPI).
use super::*;

fn u32_at(t: &[u8], o: usize) -> Option<u32> { Some(u32::from_le_bytes(t.get(o..o.checked_add(4)?)?.try_into().ok()?)) }
const PACKAGE: u32 = 1;
const UID: u32 = 2;
const THREAD: u32 = 4;

/// A processor node: its place in the table, flags, parent and ACPI processor UID.
#[derive(Clone, Copy)]
struct Node { at: usize, flags: u32, parent: usize, uid: u32 }
impl Node {
    fn id(&self) -> u32 { if self.flags & UID != 0 { self.uid } else { self.at as u32 } }
}

/// The node structures: (offset, type).
fn structures(t: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut o = 36;
    core::iter::from_fn(move || {
        let (kind, len) = (*t.get(o)?, *t.get(o + 1)? as usize);
        if len < 4 || o + len > t.len() { return None; }
        let at = o;
        o += len;
        Some((at, kind))
    })
}
fn processor(t: &[u8], at: usize) -> Option<Node> {
    if *t.get(at)? != 0 || at < 36 { return None; }
    Some(Node { at, flags: u32_at(t, at + 4)?, parent: u32_at(t, at + 8)? as usize, uid: u32_at(t, at + 12)? })
}

/// One CPU for each ACPI processor UID in `uids` (the MADT's), in that order. None: the table has none of them.
pub fn cpus(t: &[u8], uids: &[u32]) -> Option<Vec<Cpu>> {
    let nodes: Vec<Node> = structures(t).filter(|s| s.1 == 0).filter_map(|s| processor(t, s.0)).collect();
    let mut any = false;
    let v = uids.iter().enumerate().map(|(i, &uid)| {
        let leaf = nodes.iter().find(|n| n.flags & UID != 0 && n.uid == uid && !nodes.iter().any(|c| c.parent == n.at));
        let Some(leaf) = leaf else { return Cpu::unknown(i) };
        any = true;
        let up = |n: &Node| processor(t, n.parent).filter(|p| p.at < t.len() && p.at != n.at);
        // The way to the root; a table with a circle ends at some length.
        let mut way = Vec::from([*leaf]);
        while way.len() < 16 { match up(&way[way.len() - 1]) { Some(p) => way.push(p), None => break } }
        let core = (leaf.flags & THREAD != 0 && way.len() > 1) as usize;
        let package = way.iter().position(|n| n.flags & PACKAGE != 0).unwrap_or(way.len() - 1);
        let mut c = Cpu {
            package: way[package].id(), die: None, core: way[core].id(),
            cluster: way.get(core + 1).filter(|_| core + 1 < package).map(|n| n.id()), caches: Vec::new(),
        };
        let mut level = 0u8;
        for n in &way {
            let count = u32_at(t, n.at + 16).unwrap_or(0).min(16) as usize;
            let mut most = level;
            for r in 0..count {
                let mut at = u32_at(t, n.at + 20 + 4 * r).unwrap_or(0) as usize;
                let mut l = level;
                while l < 7 && at >= 36 && t.get(at) == Some(&1) {
                    l += 1;
                    if let Some(x) = cache_at(t, at, l, n.at as u64) { if !c.caches.iter().any(|o| o.level == l && o.kind == x.kind) { c.caches.push(x); } }
                    at = u32_at(t, at + 8).unwrap_or(0) as usize;
                }
                most = most.max(l);
            }
            level = most;
        }
        c.caches.sort_by_key(|x| (x.level, x.kind as u8));
        c
    }).collect();
    any.then_some(v)
}

/// The cache structure at `at`. `key`: the processor node it belongs to.
fn cache_at(t: &[u8], at: usize, level: u8, key: u64) -> Option<Cache> {
    let flags = u32_at(t, at + 4)?;
    let attr = *t.get(at + 21)?;
    let has = |bit: u32, v: Option<u32>| if flags & 1 << bit != 0 { v } else { None };
    let kind = if flags & 1 << 4 == 0 { Kind::Unified } else { match attr >> 2 & 3 { 0 => Kind::Data, 1 => Kind::Instruction, _ => Kind::Unified } };
    Some(Cache {
        size: has(0, u32_at(t, at + 12)), sets: has(1, u32_at(t, at + 16)), ways: has(2, t.get(at + 20).map(|&w| w as u32)),
        line: has(6, t.get(at + 22..at + 24).map(|b| u16::from_le_bytes([b[0], b[1]]) as u32)),
        ..Cache::new(level, kind, key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(t: &mut Vec<u8>, flags: u32, parent: u32, uid: u32, res: &[u32]) -> u32 {
        let at = t.len() as u32;
        t.extend([0, 20 + 4 * res.len() as u8, 0, 0]);
        for v in [flags, parent, uid, res.len() as u32].iter().chain(res) { t.extend(v.to_le_bytes()); }
        at
    }
    fn cache_node(t: &mut Vec<u8>, next: u32, size: u32, attr: u8) -> u32 {
        let at = t.len() as u32;
        t.extend([1, 24, 0, 0]);
        for v in [0x7fu32, next, size, 256] { t.extend(v.to_le_bytes()); }
        t.extend([4, attr, 64, 0]);
        at
    }

    /// One package with two clusters of two cores; the second level is a core's, the third the package's.
    fn table() -> Vec<u8> {
        let mut t = vec![0u8; 36];
        let l3 = cache_node(&mut t, 0, 4 << 20, 3 << 2);
        let package = node(&mut t, PACKAGE, 0, 0, &[l3]);
        for cl in 0..2 {
            let cluster = node(&mut t, UID, package, 100 + cl, &[]);
            for k in 0..2 {
                let l2 = cache_node(&mut t, 0, 512 << 10, 3 << 2);
                let d = cache_node(&mut t, l2, 64 << 10, 0);
                let i = cache_node(&mut t, l2, 32 << 10, 1 << 2);
                node(&mut t, UID | 8, cluster, cl * 2 + k, &[i, d]);
            }
        }
        t
    }

    #[test]
    fn clusters_and_caches() {
        let v = cpus(&table(), &[0, 1, 2, 3]).unwrap();
        let t = |i, n| topology(&v, i, n).unwrap();
        assert_eq!((t(3, "cluster_id"), t(3, "cluster_cpus_list"), t(3, "package_cpus_list")), ("101\n".into(), "2-3\n".into(), "0-3\n".into()));
        assert_eq!((t(3, "core_id"), t(3, "thread_siblings_list")), ("3\n".into(), "3\n".into()));
        let k = |x, n| cache(&v, 3, x, n).unwrap();
        assert_eq!(v[3].caches.iter().map(|c| (c.level, c.kind)).collect::<Vec<_>>(),
                   [(1, Kind::Data), (1, Kind::Instruction), (2, Kind::Unified), (3, Kind::Unified)]);
        assert_eq!((k(0, "size"), k(1, "size"), k(2, "size"), k(3, "size")), ("64K\n".into(), "32K\n".into(), "512K\n".into(), "4096K\n".into()));
        assert_eq!((k(2, "shared_cpu_list"), k(3, "shared_cpu_list"), k(3, "coherency_line_size")), ("3\n".into(), "0-3\n".into(), "64\n".into()));
    }

    #[test]
    fn threads() {
        let mut t = vec![0u8; 36];
        let package = node(&mut t, PACKAGE | UID, 0, 7, &[]);
        for core in 0..2 {
            let c = node(&mut t, 0, package, 0, &[]);
            for th in 0..2 { node(&mut t, UID | THREAD | 8, c, core * 2 + th, &[]); }
        }
        let v = cpus(&t, &[0, 1, 2, 3]).unwrap();
        assert_eq!(topology(&v, 2, "thread_siblings_list").unwrap(), "2-3\n");
        assert_eq!(topology(&v, 2, "physical_package_id").unwrap(), "7\n");
        assert_eq!(topology(&v, 2, "cluster_id").unwrap(), "-1\n");
    }

    /// Cut off anywhere, or with any byte wrong, the table ends the walk and nothing else.
    #[test]
    fn broken_tables() {
        let t = table();
        for n in 0..t.len() { let _ = cpus(&t[..n], &[0, 1, 2, 3]); }
        for i in 36..t.len() { for b in [0, 1, 36, 0xff] { let mut x = t.clone(); x[i] = b; let _ = cpus(&x, &[0, 1, 2, 3]); } }
        assert_eq!(cpus(&t, &[9]), None);
        assert_eq!(cpus(&[], &[0]), None);
    }
}
