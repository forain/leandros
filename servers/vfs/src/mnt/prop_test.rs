//! Host tests: the changes of the trees against plain versions of them that look at all mounts for each one, on random trees; and the
//! time that they take with thousands of mounts.

use super::*;
extern crate std;
use std::{format, println, string::String};

const ROUNDS: usize = 20_000;

/// The versions without an index.
mod plain {
use super::super::*;
pub fn receivers(g: &Trees, from: Level, sb: SbId, at: &[u8], skip: &[u32], mut new: impl FnMut() -> u32) -> Result<(Vec<Level>, Vec<Recv>), i32> {
    let (mut levels, mut out) = (Vec::new(), Vec::new());
    push(&mut levels, from)?;
    let mut l = 0;
    while l < levels.len() {
        let gr = levels[l].group;
        for (&ns, t) in g.iter() {
            for m in t.mnts.iter().filter(|m| (m.group == gr || m.master == gr) && !skip.contains(&m.id)) {
                let slave = m.group != gr;
                if slave && m.group != 0 {
                    if !levels.iter().any(|x| x.group == m.group) {
                        let groups = list(levels[l].groups.iter().map(|_| new()))?;
                        let masters = list(levels[l].groups.iter().copied())?;
                        push(&mut levels, Level { group: m.group, groups, masters })?;
                    }
                    continue; // comes with its peers
                }
                if m.sb != sb { continue; }
                if let Some(mp) = shows(m, at) { push(&mut out, Recv { ns, id: m.id, mp: boxed(mp)?, level: l, slave })?; }
            }
        }
        l += 1;
    }
    Ok((levels, out))
}

pub fn leaving(g: &Trees, ns: NsId, id: u32, all: bool) -> Result<Vec<(NsId, u32)>, i32> {
    let t = &g.get(&ns).ok_or(-22)?.mnts;
    let mut set: Vec<(NsId, u32)> = Vec::new();
    push(&mut set, (ns, id))?;
    let mut i = 0;
    while all && i < set.len() {
        let of = t.iter().find(|m| m.id == set[i].1).ok_or(-22)?;
        for c in t.iter().filter(|c| c.parent == of.id && !(of.over_root && carried(c))) { push(&mut set, (ns, c.id))?; }
        i += 1;
    }
    let first = set.len();
    for i in 0..first {
        let Some(m) = t.iter().find(|m| m.id == set[i].1) else { continue };
        let Some(p) = t.iter().find(|p| p.id == m.parent && p.group != 0) else { continue };
        let Some(at) = place(p, &m.mp)? else { continue };
        for r in receivers(g, Level { group: p.group, groups: Vec::new(), masters: Vec::new() }, p.sb, &at, &[p.id], || 0)?.1 {
            // The lowest one: others stand on it.
            if let Some(c) = g[&r.ns].mnts.iter().find(|c| c.parent == r.id && c.mp == r.mp) {
                if !set.contains(&(r.ns, c.id)) { push(&mut set, (r.ns, c.id))?; }
            }
        }
    }
    // Would something be left of `c`: it stays, or a mount on its root does and takes its place?
    fn left(t: &[Mnt], c: &Mnt, goes: &dyn Fn(u32) -> bool) -> bool { !goes(c.id) || t.iter().any(|q| q.parent == c.id && &*q.mp == b"/" && left(t, q, goes)) }
    // From the end, where the ones further down are; again while one that stays keeps the one below it.
    loop {
        let n = set.len();
        for i in (first..n).rev() {
            let (ns, id) = set[i];
            let t = &g[&ns].mnts;
            let goes = |id: u32| set.contains(&(ns, id));
            let Some(m) = t.iter().find(|m| m.id == id) else { continue };
            // A locked one covers something that its namespace may not see; it goes only with its parent.
            if (m.locked & LOCK_MNT != 0 && !goes(m.parent))
                || t.iter().any(|c| c.parent == id && &*c.mp != b"/" && !(m.over_root && carried(c)) && left(t, c, &goes)) { set.remove(i); }
        }
        if set.len() == n { return Ok(set); }
    }
}

pub fn remove(g: &mut Trees, set: &[(NsId, u32)]) -> Result<Vec<Mnt>, i32> {
    let (mut dead, mut gone, mut ended) = (Vec::new(), Pages::new(), Vec::new());
    if !gone.reserve(set.len()) { return Err(-12); }
    dead.try_reserve_exact(set.len()).map_err(|_| -12)?;
    for &(ns, id) in set {
        let t = &g[&ns].mnts;
        let Some(m) = t.iter().find(|m| m.id == id) else { continue };
        gone.append([gone_of(m, t.iter().filter(|c| c.parent == id && c.locked & LOCK_MNT != 0))?]);
        push(&mut ended, (m.group, m.master))?;
    }
    if !note_gone(gone) { return Err(-12); }
    // What came along onto `/` goes back, and what is on the root of a mount that goes gets its place.
    let mut again = true;
    while core::mem::take(&mut again) {
        for &(ns, id) in set {
            let Some(t) = g.get_mut(&ns).map(|t| &mut t.mnts) else { continue };
            let Some(i) = t.iter().position(|m| m.id == id) else { continue };
            let below = t[i].parent;
            if t[i].over_root { again |= carry(t, id, below) != 0; }
            if let Some(q) = t.iter().rposition(|q| q.parent == id && &*q.mp == b"/" && !set.contains(&(ns, q.id))) {
                t[q].parent = below;
                let mp = core::mem::take(&mut t[i].mp);
                t[i].mp = core::mem::replace(&mut t[q].mp, mp);
                again = true;
            }
        }
    }
    for &(ns, id) in set {
        if let Some(t) = g.get_mut(&ns).map(|t| &mut t.mnts) { if let Some(i) = t.iter().position(|m| m.id == id) { dead.push(t.remove(i)); } }
        changed(g, ns);
    }
    end_groups(g, &ended);
    Ok(dead)
}

pub fn end_groups(g: &mut Trees, was: &[(u32, u32)]) {
    // As often as a master of the list may have ended itself.
    for _ in 0..was.len() {
        let mut any = false;
        for &(gr, master) in was.iter().filter(|w| w.0 != 0) {
            if !g.values().any(|t| t.mnts.iter().any(|m| m.master == gr)) || g.values().any(|t| t.mnts.iter().any(|m| m.group == gr)) { continue; }
            for m in g.values_mut().flat_map(|t| t.mnts.iter_mut()).filter(|m| m.master == gr) { m.master = master; }
            any = true;
        }
        if !any { return; }
    }
}

}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
    fn one_in(&mut self, n: usize) -> bool { self.below(n) == 0 }
}

/// Up to four trees of up to 24 mounts: few places and few groups, so that much meets. What the kernel keeps to holds: a group has one
/// master, which has a lower number, and a mount has at most one on its root.
fn random(r: &mut Rng) -> Trees {
    const MP: [&[u8]; 9] = [b"/a", b"/b", b"/a/b", b"/dev", b"/run/x", b"/.leandros-sb/1", b"/a", b"/a/b/c", b"//gone"];
    const ROOT: [&[u8]; 7] = [b"/", b"/", b"/a", b"/a/b", b"/.leandros-sb", b"/.leandros-sb/1", b"/b"];
    let groups = 1 + r.below(7);
    let mut master = [0; 8];
    for g in 1..=groups { master[g] = r.below(g) as u32; }
    let (mut g, mut id) = (Trees::new(), 1);
    for ns in 0..1 + r.below(4) {
        let mut t: Vec<Mnt> = Vec::new();
        for i in 0..1 + r.below(24) {
            let on = if i == 0 { 0 } else { t[if r.one_in(3) { r.below(i) } else { i - 1 - r.below(i.min(3)) }].id };
            let top = i > 0 && r.one_in(4) && !t.iter().any(|m| m.parent == on && &*m.mp == b"/");
            let mut m = mk(id, on, if i == 0 || top { b"/" } else { MP[r.below(MP.len())] }, if i == 0 { b"/" } else { ROOT[r.below(ROOT.len())] }, 0).unwrap();
            m.sb = 1 + r.one_in(5) as u32;
            if !r.one_in(3) { m.group = 1 + r.below(groups) as u32; m.master = master[m.group as usize]; }
            else if r.one_in(2) { m.master = 1 + r.below(groups) as u32; }
            if r.one_in(8) { m.locked = LOCK_MNT; }
            m.over_root = top && r.one_in(2);
            id += 1;
            t.push(m);
        }
        // The order in a table is not always that of the tree.
        if r.one_in(3) { for i in 1..t.len() { let k = 1 + r.below(t.len() - 1); t.swap(i, k); } }
        g.insert(ns as NsId * 3 + 1, MntNs { owner_user: ns as _, mnts: t, seq: 0 });
    }
    g
}
fn copy(g: &Trees) -> Trees {
    g.iter().map(|(&ns, t)| (ns, MntNs { owner_user: t.owner_user, mnts: t.mnts.iter().map(|m| m.try_clone().unwrap()).collect(), seq: t.seq })).collect()
}
fn text(m: &Mnt) -> String {
    format!("{} on {} {} root {} group {} master {} locked {} {}", m.id, m.parent, String::from_utf8_lossy(&m.mp), String::from_utf8_lossy(&m.root), m.group, m.master, m.locked, m.over_root)
}
fn all(g: &Trees) -> Vec<String> { g.iter().flat_map(|(ns, t)| t.mnts.iter().map(move |m| format!("{ns}: {}", text(m)))).collect() }
/// Of the mounts of [`random`]: other tests run, too.
fn gone() -> Vec<(u32, Vec<Box<[u8]>>)> {
    let mut v: Vec<_> = core::mem::replace(&mut *GONE.lock(), Pages::new()).into_iter().filter(|g| g.id < 10_000).map(|g| (g.id, g.covers.to_vec())).collect();
    v.sort();
    v
}

#[test]
fn same_as_plain() {
    let mut r = Rng(0x1234_5678_9abc_def1);
    let (mut more, mut most, mut stay) = (0, 0, 0);
    for round in 0..ROUNDS {
        let g = random(&mut r);
        for (&ns, t) in &g {
            let x = Tree::new(ns, &t.mnts).unwrap();
            let names = x.names(&t.mnts).unwrap();
            for i in 0..t.mnts.len() {
                let at = ns_mountpoint(&t.mnts, i);
                assert_eq!(x.mountpoint(&t.mnts, i as u32).unwrap(), at);
                assert_eq!(names.shown(i as u32), walk_idx(&t.mnts, &at).is_some_and(|(k, _)| k == i), "round {round}: mount {i} of {ns}, {:#?}", all(&g));
            }
            let m = &t.mnts[r.below(t.mnts.len())];
            if m.parent == 0 { continue; }
            let whole = r.one_in(2);
            let set = leaving(&g, ns, m.id, whole).unwrap();
            let want = plain::leaving(&g, ns, m.id, whole).unwrap();
            assert_eq!(set.ids(&g).collect::<Vec<_>>(), want, "round {round}: {} of {ns}, {whole}, {:#?}", m.id, all(&g));
            (more, most) = (more + (want.iter().any(|x| x.0 != ns)) as u32, most.max(want.len()));
            stay += (!whole && want.len() == 1) as u32;
            let (mut a, mut b) = (copy(&g), copy(&g));
            gone();
            let mut dead: Vec<_> = remove(&mut a, set).unwrap().iter().map(|m| (m.id, m.sb)).collect();
            let gone_a = gone();
            let dead_b = plain::remove(&mut b, &want).unwrap();
            assert_eq!(all(&a), all(&b), "round {round}: {} of {ns}, {whole}, {:#?}", m.id, all(&g));
            assert_eq!(gone_a, gone());
            let mut want: Vec<_> = dead_b.iter().map(|m| (m.id, m.sb)).collect();
            dead.sort(); want.sort();
            assert_eq!(dead, want);
        }
    }
    println!("{more} umounts reached another tree, {stay} took one mount, the largest {most}");
    assert!(more > 1000 && most > 12);
}

#[test]
fn receivers_as_plain() {
    let mut r = Rng(0xfeed_beef_1234_5671);
    let mut n = 0;
    for round in 0..ROUNDS {
        let g = random(&mut r);
        let from = 1 + r.below(7) as u32;
        let level = || Level { group: from, groups: alloc::vec![from, 0], masters: alloc::vec![0, 7] };
        let mut skip: Vec<u32> = (0..r.below(4)).map(|_| 1 + r.below(30) as u32).collect();
        skip.sort();
        let at: &[u8] = [&b"/a"[..], b"/a/b", b"/", b"/.leandros-sb/1/x"][r.below(4)];
        let show = |x: (Vec<Level>, Vec<Recv>)| (x.0.into_iter().map(|l| (l.group, l.groups, l.masters)).collect::<Vec<_>>(), x.1.into_iter().map(|r| (r.ns, r.id, r.mp, r.level, r.slave)).collect::<Vec<_>>());
        let (mut a, mut b) = (100, 100);
        let got = show(receivers(&g, level(), 1, at, &skip, || { a += 1; a }).unwrap());
        assert_eq!(got, show(plain::receivers(&g, level(), 1, at, &skip, || { b += 1; b }).unwrap()), "round {round}: {:#?}", all(&g));
        n += (got.0.len() > 2 && got.1.len() > 2) as u32;
    }
    assert!(n > 1000);
}

/// `n` shared mounts below one in each of `peers` trees.
fn large(n: u32, peers: u16) -> Trees {
    (1..=peers).map(|ns| {
        let id = |i: u32| ns as u32 * 10_000 + i;
        let mut t = alloc::vec![mk(id(1), 0, b"/", b"/", 0, ).unwrap(), mk(id(2), id(1), b"/s", b"/s", 0).unwrap()];
        t[1].group = 1;
        for i in 0..n {
            let mut m = mk(id(3 + i), id(2), format!("/{i}").as_bytes(), b"/d", 0).unwrap();
            m.group = 2 + i;
            t.push(m);
        }
        (ns, MntNs { owner_user: 0, mnts: t, seq: 0 })
    }).collect()
}
/// No limit for the time: a loaded machine would exceed it. `cargo test -- --nocapture` shows it.
#[test]
fn thousands() {
    for n in [1000, 2000, 4000] {
        let mut g = large(n, 6);
        let start = std::time::Instant::now();
        let set = leaving(&g, 1, 10_002, true).unwrap();
        let found = start.elapsed();
        assert!(set.ids(&g).take(1 + n as usize).eq((2..3 + n).map(|i| (1, 10_000 + i))));
        assert_eq!(set.set.len(), 1 + 6 * n as usize);
        let dead = remove(&mut g, set).unwrap();
        println!("{} mounts of 6 trees: found in {found:?}, all in {:?}", dead.len(), start.elapsed());
        assert_eq!((dead.len(), g[&1].mnts.len()), (1 + 6 * n as usize, 1));
        assert!((2..7).all(|ns| g[&ns].mnts.len() == 2));
    }
}

/// `vfs.mnttree=`: 0 and off switch it off, anything else on, and the last one counts.
#[test]
fn option() {
    for (line, want) in [("a vfs.mnttree=1", true), ("vfs.mnttree=0", false), ("vfs.mnttree=on", true), ("vfs.mnttree=off b", false), ("vfs.mnttree=0 vfs.mnttree=1", true),
                         ("vfs.mnttree=1 vfs.mnttree=0", false), ("vfs.mnttree=1 vfs.mnttree", true), ("xvfs.mnttree=0", true)] {
        crate::devtmpfs::set_cmdline(line);
        assert_eq!(super::super::first_tree_wanted(), want, "{line}");
    }
    assert_eq!(super::super::first_tree_text(), "mode off\nwanted on\nerror 0\n");
}

/// pivot_root with the root mounted on another `/`: the new root takes its place there, the old one goes to `put_old` with all on it.
#[test]
fn pivot_on_a_covered_root() {
    let tree = |group, over| {
        let mut t: Vec<Mnt> = [(1, 0, "/"), (2, 1, "/home"), (3, 1, "/"), (4, 3, "/dev"), (5, 3, "/new"), (6, 5, "/data")].iter()
            .map(|&(id, on, mp): &(u32, u32, &str)| mk(id, on, mp.as_bytes(), format!("/r{id}").as_bytes(), 0).unwrap()).collect();
        (t[0].group, t[2].over_root, t[2].locked) = (group, over, LOCK_MNT);
        t
    };
    let at = |t: &[Mnt], p: &str| walk(t, p.as_bytes()).map(|x| String::from_utf8(x.backing).unwrap()).unwrap();
    for over in [false, true] {
        let mut t = tree(0, over);
        assert!(pivot(&mut t, b"/new", b"/new/old").is_ok());
        for (p, want) in [("/", "/r5"), ("/data/x", "/r6/x"), ("/old", "/r3"), ("/old/dev/null", "/r4/null"), ("/home", "/r5/home"), ("/dev", "/r5/dev")] {
            assert_eq!(at(&t, p), want, "{p}");
        }
        assert!((t[4].parent, t[4].locked, t[2].parent, t[2].locked, t[2].over_root) == (1, LOCK_MNT, 5, 0, false));
        // The same place twice, as crun does: the old root is on top until it is unmounted.
        let mut t = tree(0, over);
        assert!(pivot(&mut t, b"/new", b"/new").is_ok());
        assert_eq!(at(&t, "/x"), "/r3/x");
        t.retain(|m| m.id != 3 && m.id != 4);
        assert_eq!(at(&t, "/x"), "/r5/x");
    }
    let mut t = tree(1, false);
    assert!(matches!(pivot(&mut t, b"/new", b"/new/old"), Err(-22)));
}
