//! The device tree: `/cpus` with its `cpu-map` and cache nodes (Raspberry Pi 5, QEMU's virt machine).
use super::*;

struct Node<'a> { name: &'a [u8], parent: usize, props: Vec<(&'a [u8], &'a [u8])> }
impl<'a> Node<'a> {
    fn prop(&self, n: &str) -> Option<&'a [u8]> { self.props.iter().find(|p| p.0 == n.as_bytes()).map(|p| p.1) }
    fn num(&self, n: &str) -> Option<u32> { self.prop(n).and_then(|v| be(v, 0)) }
}
fn be(t: &[u8], o: usize) -> Option<u32> { Some(u32::from_be_bytes(t.get(o..o.checked_add(4)?)?.try_into().ok()?)) }
fn text(t: &[u8], o: usize) -> Option<&[u8]> { let s = t.get(o..)?; Some(&s[..s.iter().position(|&c| c == 0)?]) }

const NONE: usize = usize::MAX;
/// The nodes below `/cpus` and all others that are a cache; a parent that is not among them is NONE.
fn nodes(t: &[u8]) -> Option<Vec<Node<'_>>> {
    if be(t, 0)? != 0xd00d_feed { return None; }
    let (mut o, strings) = (be(t, 8)? as usize, be(t, 12)? as usize);
    let mut open: Vec<(Node, bool)> = Vec::new(); // the way from the root, and whether it is below /cpus
    let mut done: Vec<Node> = Vec::new();
    let mut ids: Vec<usize> = Vec::new(); // of the nodes in `open`, places in `done`
    loop {
        let token = be(t, o)?;
        o += 4;
        match token {
            1 => {
                let name = text(t, o)?;
                o = (o + name.len() + 1).next_multiple_of(4);
                if open.len() >= 32 { return None; }
                let in_cpus = open.last().is_some_and(|p| p.1) || (open.len() == 1 && name == b"cpus");
                let parent = ids.last().copied().unwrap_or(NONE);
                open.push((Node { name, parent, props: Vec::new() }, in_cpus));
                // The place is taken now, so that children can name it.
                ids.push(if in_cpus { done.push(Node { name, parent, props: Vec::new() }); done.len() - 1 } else { NONE });
            }
            2 => {
                let (n, in_cpus) = open.pop()?;
                let id = ids.pop()?;
                if in_cpus { done[id].props = n.props; } else if n.prop("cache-level").is_some() { done.push(n); }
                if open.is_empty() { return Some(done); }
            }
            3 => {
                let (len, name) = (be(t, o)? as usize, be(t, o + 4)? as usize);
                let v = t.get(o + 8..(o + 8).checked_add(len)?)?;
                open.last_mut()?.0.props.push((text(t, strings.checked_add(name)?)?, v));
                o = (o + 8 + len).next_multiple_of(4);
            }
            4 => {}
            _ => return None,
        }
    }
}

/// `n` of the name `<what>n`.
fn number(name: &[u8], what: &str) -> Option<u32> { core::str::from_utf8(name.strip_prefix(what.as_bytes())?).ok()?.parse().ok() }

/// One CPU for each MPIDR in `mpidrs` (affinity bits only), in that order. None: no tree, or it has none of them.
pub fn cpus(t: &[u8], mpidrs: &[u64]) -> Option<Vec<Cpu>> {
    let all = nodes(t)?;
    let root = all.iter().position(|n| n.parent == NONE && n.name == b"cpus")?;
    let cells = all[root].num("#address-cells").unwrap_or(1);
    let phandle = |p: u32| all.iter().position(|n| n.num("phandle").or(n.num("linux,phandle")) == Some(p));
    let mut any = false;
    let v = mpidrs.iter().enumerate().map(|(i, &mpidr)| {
        let reg = |n: &Node| {
            let r = n.prop("reg")?;
            if cells >= 2 { Some((be(r, 0)? as u64) << 32 | be(r, 4)? as u64) } else { be(r, 0).map(|v| v as u64) }
        };
        let Some(me) = all.iter().position(|n| n.parent == root && n.prop("device_type").is_none_or(|d| d == b"cpu\0") && reg(n) == Some(mpidr))
            else { return Cpu::unknown(i) };
        any = true;
        let mut c = place(&all, root, &phandle, me).unwrap_or(Cpu::unknown(i));
        // The first level is in the node of the CPU.
        for (kind, pre) in [(Kind::Data, "d-cache"), (Kind::Instruction, "i-cache"), (Kind::Unified, "cache")] {
            if all[me].num(&format!("{pre}-size")).is_some() { c.caches.push(described(&all[me], pre, Cache::new(1, kind, me as u64))); }
        }
        let (mut at, mut level) = (me, 1u8);
        while let Some(next) = all[at].num("next-level-cache").and_then(phandle) {
            level = all[next].num("cache-level").and_then(|l| u8::try_from(l).ok()).unwrap_or(level + 1).max(level + 1);
            if level > 7 { break; }
            c.caches.push(described(&all[next], "cache", Cache::new(level, Kind::Unified, next as u64)));
            at = next;
        }
        c
    }).collect();
    any.then_some(v)
}

fn described(n: &Node, pre: &str, mut c: Cache) -> Cache {
    let v = |s: &str| n.num(&format!("{pre}-{s}")).filter(|&v| v != 0);
    (c.size, c.sets, c.line) = (v("size"), v("sets"), v("line-size").or(v("block-size")));
    if let (Some(size), Some(sets), Some(line)) = (c.size, c.sets, c.line) { c.ways = size.checked_div(sets.saturating_mul(line)).filter(|&w| w != 0); }
    c
}

/// Where `cpu-map` has the CPU of node `me`: sockets, clusters (the outermost one counts), cores and threads.
fn place(all: &[Node], root: usize, phandle: &impl Fn(u32) -> Option<usize>, me: usize) -> Option<Cpu> {
    let map = all.iter().position(|n| n.parent == root && n.name == b"cpu-map")?;
    let mut at = all.iter().position(|n| {
        (number(n.name, "core").is_some() || number(n.name, "thread").is_some()) && n.num("cpu").and_then(phandle) == Some(me)
    })?;
    let mut c = Cpu::default();
    for _ in 0..32 {
        if at == map { return Some(c); }
        let n = all.get(at)?;
        if let Some(k) = number(n.name, "core") { c.core = k; }
        if let Some(k) = number(n.name, "cluster") { c.cluster = Some(k); }
        if let Some(k) = number(n.name, "socket") { c.package = k; }
        at = n.parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fdt { s: Vec<u8>, names: Vec<u8> }
    impl Fdt {
        fn word(&mut self, v: u32) { self.s.extend(v.to_be_bytes()); }
        fn pad(&mut self) { while self.s.len() % 4 != 0 { self.s.push(0); } }
        fn node(&mut self, n: &str, f: impl FnOnce(&mut Self)) {
            self.word(1); self.s.extend(n.as_bytes()); self.s.push(0); self.pad();
            f(self);
            self.word(2);
        }
        fn prop(&mut self, n: &str, d: &[u8]) {
            let at = self.names.len() as u32;
            self.names.extend(n.as_bytes()); self.names.push(0);
            self.word(3); self.word(d.len() as u32); self.word(at); self.s.extend(d); self.pad();
        }
        fn num(&mut self, n: &str, v: u32) { self.prop(n, &v.to_be_bytes()); }
        fn blob(mut self) -> Vec<u8> {
            self.word(9);
            let mut b = Vec::new();
            let (s, n) = (self.s.len() as u32, self.names.len() as u32);
            for v in [0xd00d_feed, 40 + s + n, 40, 40 + s, 40, 17, 16, 0, n, s] { b.extend(v.to_be_bytes()); }
            b.extend(self.s); b.extend(self.names);
            b
        }
    }

    /// Four CPUs with a second level of their own and one third level, as the Raspberry Pi 5; `map`: two clusters in a cpu-map.
    fn tree(map: bool) -> Vec<u8> {
        let mut f = Fdt::default();
        f.node("", |f| {
            f.node("cpus", |f| {
                f.num("#address-cells", 1);
                for i in 0..4 {
                    f.node(&format!("cpu@{i}"), |f| {
                        f.prop("device_type", b"cpu\0");
                        f.num("reg", i << 8);
                        f.num("phandle", 1 + i);
                        f.num("d-cache-size", 0x10000); f.num("d-cache-line-size", 64); f.num("d-cache-sets", 256);
                        f.num("i-cache-size", 0x10000);
                        f.num("next-level-cache", 10 + i);
                        f.node("l2-cache", |f| {
                            f.num("phandle", 10 + i); f.num("cache-level", 2); f.num("cache-size", 0x80000);
                            f.num("cache-line-size", 64); f.num("cache-sets", 1024); f.num("next-level-cache", 20);
                        });
                    });
                }
                if map {
                    f.node("cpu-map", |f| for c in 0..2 { f.node(&format!("cluster{c}"), |f| for k in 0..2 {
                        f.node(&format!("core{k}"), |f| f.num("cpu", 1 + c * 2 + k));
                    }); });
                }
            });
            f.node("l3-cache", |f| { f.num("phandle", 20); f.num("cache-level", 3); f.num("cache-size", 0x200000); });
        });
        f.blob()
    }
    const IDS: [u64; 4] = [0, 0x100, 0x200, 0x300];

    #[test]
    fn caches_of_a_pi5() {
        let v = cpus(&tree(false), &IDS).unwrap();
        let k = |x, n| cache(&v, 2, x, n).unwrap();
        assert_eq!(v[2].caches.iter().map(|c| (c.level, c.kind)).collect::<Vec<_>>(),
                   [(1, Kind::Data), (1, Kind::Instruction), (2, Kind::Unified), (3, Kind::Unified)]);
        assert_eq!((k(0, "size"), k(0, "ways_of_associativity"), k(2, "size"), k(2, "ways_of_associativity")), ("64K\n".into(), "4\n".into(), "512K\n".into(), "8\n".into()));
        assert_eq!((k(0, "shared_cpu_list"), k(2, "shared_cpu_list"), k(3, "shared_cpu_list")), ("2\n".into(), "2\n".into(), "0-3\n".into()));
        assert_eq!(cache(&v, 2, 3, "number_of_sets"), None);
        assert_eq!((v[2].core, v[2].package, v[2].cluster), (2, 0, None));
    }

    #[test]
    fn a_cpu_map() {
        let v = cpus(&tree(true), &IDS).unwrap();
        assert_eq!(topology(&v, 3, "core_id").unwrap(), "1\n");
        assert_eq!(topology(&v, 3, "cluster_id").unwrap(), "1\n");
        assert_eq!(topology(&v, 3, "cluster_cpus_list").unwrap(), "2-3\n");
        assert_eq!(topology(&v, 3, "thread_siblings_list").unwrap(), "3\n");
        assert_eq!(topology(&v, 3, "package_cpus_list").unwrap(), "0-3\n");
    }

    #[test]
    fn broken_trees() {
        let t = tree(true);
        for n in 0..t.len() { let _ = cpus(&t[..n], &IDS); }
        for i in 0..t.len() { for b in [0, 1, 0x7f, 0xff] { let mut x = t.clone(); x[i] = b; let _ = cpus(&x, &IDS); } }
        assert_eq!(cpus(&t, &[77]), None);
    }
}
