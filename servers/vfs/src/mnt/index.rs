//! Indexes for one step under the lock of the trees, so that a change of thousands of mounts looks at each of them a few times and
//! not at all of them for each. All allocations can fail, and none is above 32 KiB with 4096 mounts in a tree.

use super::*;

pub(super) const NO: u32 = u32::MAX;

/// Heads of chains of what belongs to a group. The numbers of groups are given out from 1, so their low bits spread them.
struct Heads(Pages<u32>, u32);
impl Heads {
    fn new(n: usize) -> Result<Self, i32> { let n = n.max(1).next_power_of_two(); Ok(Heads(Pages::filled(n, NO)?, n as u32 - 1)) }
    fn at(&mut self, group: u32) -> &mut u32 { &mut self.0[(group & self.1) as usize] }
    fn get(&self, group: u32) -> u32 { self.0[(group & self.1) as usize] }
}

/// The mounts of all trees by the group they are in and by the one they receive from.
pub(super) struct Reach<'a> { trees: Pages<(NsId, &'a [Mnt])>, nodes: Pages<Node>, heads: Heads, run: u32 }
struct Node { group: u32, tree: u32, i: u32, next: u32, seen: u32 }
/// A mount that a change reaches. `tree`: which of all trees by their number. `slave`: it only receives from the group.
pub(super) struct Reached<'a> { pub level: usize, pub tree: usize, pub ns: NsId, pub i: usize, pub m: &'a Mnt, pub slave: bool }
impl<'a> Reach<'a> {
    pub fn new(g: &'a BTreeMap<NsId, MntNs>) -> Result<Self, i32> {
        let mut trees = Pages::new();
        for (&ns, t) in g { trees.push((ns, &t.mnts[..]))?; }
        let (mut nodes, mut heads) = (Pages::new(), Heads::new(g.values().map(|t| t.mnts.len()).sum())?);
        // From the end, so that a chain has the order of the trees.
        for (k, t) in g.values().enumerate().rev() {
            for (i, m) in t.mnts.iter().enumerate().rev() {
                for group in [m.group, if m.master == m.group { 0 } else { m.master }] {
                    if group == 0 { continue; }
                    let n = nodes.len() as u32;
                    nodes.push(Node { group, tree: k as u32, i: i as u32, next: core::mem::replace(heads.at(group), n), seen: 0 })?;
                }
            }
        }
        Ok(Reach { trees, nodes, heads, run: 0 })
    }
    /// The first node of a group.
    fn first(&self, group: u32) -> u32 {
        let mut k = self.heads.get(group);
        while k != NO && self.nodes[k as usize].group != group { k = self.nodes[k as usize].next; }
        k
    }
    /// Is the group new in this run?
    fn enter(&mut self, group: u32) -> bool {
        let k = self.first(group) as usize;
        k != NO as usize && core::mem::replace(&mut self.nodes[k].seen, self.run) != self.run
    }
    /// `f` for all mounts but `skip` (sorted) that receive from the group: its members, and the slaves of every group reached with
    /// their peers. The groups in the order in which they are reached, each with the place in this list of the one it receives from;
    /// the mounts in that order, and within a group in that of the trees.
    pub fn run(&mut self, group: u32, skip: &[u32], mut f: impl FnMut(Reached<'a>) -> Result<(), i32>) -> Result<Pages<(u32, usize)>, i32> {
        let mut levels = Pages::new();
        self.run += 1;
        self.enter(group);
        levels.push((group, 0))?;
        let (mut level, mut n) = (0, 1);
        while level < n {
            let group = levels[level].0;
            let mut k = self.heads.get(group);
            while k != NO {
                let Node { group: of, tree, i, next, .. } = self.nodes[k as usize];
                k = next;
                if of != group { continue; }
                let (ns, t) = self.trees[tree as usize];
                let m = &t[i as usize];
                if skip.binary_search(&m.id).is_ok() { continue; }
                let slave = m.group != group;
                if slave && m.group != 0 {
                    if self.enter(m.group) { levels.push((m.group, level))?; n += 1; }
                    continue; // comes with its peers
                }
                f(Reached { level, tree: tree as usize, ns, i: i as usize, m, slave })?;
            }
            level += 1;
        }
        Ok(levels)
    }
}

/// A tree by its edges; mounts are their places in the table, [`NO`] is none.
pub(super) struct Tree { pub ns: NsId, pub par: Vec<u32>, kid: Vec<u32>, next: Vec<u32>, pub st: Vec<u8> }
impl Tree {
    pub fn new(ns: NsId, t: &[Mnt]) -> Result<Self, i32> {
        fn full<T: Copy>(n: usize, x: T) -> Result<Vec<T>, i32> {
            let mut v = Vec::new();
            v.try_reserve_exact(n).map_err(|_| -12)?;
            v.resize(n, x);
            Ok(v)
        }
        let n = t.len();
        let mut ids = full(n, (0, 0))?;
        for (i, m) in t.iter().enumerate() { ids[i] = (m.id, i as u32); }
        ids.sort_unstable();
        let (mut par, mut kid, mut next) = (full(n, NO)?, full(n, NO)?, full(n, NO)?);
        for (i, m) in t.iter().enumerate().rev() {
            if m.parent == 0 { continue; }
            let Ok(p) = ids.binary_search_by_key(&m.parent, |x| x.0) else { continue };
            par[i] = ids[p].1;
            next[i] = core::mem::replace(&mut kid[par[i] as usize], i as u32);
        }
        Ok(Tree { ns, par, kid, next, st: full(n, 0)? })
    }
    /// The mounts on a mount, in the order of the table.
    pub fn on(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        let some = |i: u32| (i != NO).then_some(i);
        core::iter::successors(some(self.kid[i as usize]), move |&c| some(self.next[c as usize]))
    }
    /// As [`super::ns_mountpoint`].
    pub fn mountpoint(&self, t: &[Mnt], i: u32) -> Result<Vec<u8>, i32> {
        let up = || core::iter::successors(Some(i), |&i| Some(self.par[i as usize]).filter(|&p| p != NO)).take(256)
            .map(|i| &t[i as usize]).filter(|m| m.parent != 0 && &*m.mp != b"/").map(|m| &m.mp[..]);
        let mut at: usize = up().map(|p| p.len()).sum();
        if at == 0 { return copied(b"/"); }
        let mut v = Vec::new();
        v.try_reserve_exact(at).map_err(|_| -12)?;
        v.resize(at, 0);
        for p in up() { at -= p.len(); v[at..at + p.len()].copy_from_slice(p); }
        Ok(v)
    }
    pub fn names<'a>(&'a self, t: &'a [Mnt]) -> Result<Names<'a>, i32> {
        let mut v = Vec::new();
        v.try_reserve_exact(t.len()).map_err(|_| -12)?;
        v.extend((0..t.len() as u32).filter(|&i| self.par[i as usize] != NO));
        v.sort_unstable_by(|&a, &b| (self.par[a as usize], &t[a as usize].mp, a).cmp(&(self.par[b as usize], &t[b as usize].mp, b)));
        Ok(Names { tree: self, t, v })
    }
}

/// The mounts of a tree by what they are on and their mount point there.
pub(super) struct Names<'a> { tree: &'a Tree, t: &'a [Mnt], v: Vec<u32> }
impl Names<'_> {
    /// The last one at the place `mp` of the mount `p`.
    fn last(&self, p: u32, mp: &[u8]) -> Option<u32> {
        let key = |c: u32| (self.tree.par[c as usize], &self.t[c as usize].mp[..]);
        let n = self.v.partition_point(|&c| key(c) <= (p, mp));
        self.v[..n].last().copied().filter(|&c| key(c) == (p, mp))
    }
    /// Does a walk to its mount point end at the mount `i`? (As [`walk_idx`], which looks at all mounts for each step.)
    pub fn shown(&self, mut i: u32) -> bool {
        if self.last(i, b"/").is_some() { return false; }
        for _ in 0..256 {
            let (p, mp) = (self.tree.par[i as usize], &self.t[i as usize].mp[..]);
            if p == NO { return self.t[i as usize].parent == 0 && root_idx(self.t) == Some(i as usize); }
            if self.last(p, mp) != Some(i) { return false; }
            // One at a place further up covers it, and so does one on the root of what it is on.
            if mp != b"/" && (moves::is_out(mp) || self.last(p, b"/").is_some()
                || (1..mp.len()).any(|n| mp[n] == b'/' && self.last(p, &mp[..n]).is_some())) { return false; }
            i = p;
        }
        false
    }
}

/// Peer groups that mounts leave: the slaves of one that has no members any more receive from its master.
pub(super) struct Ended { all: Pages<End>, heads: Heads }
struct End { group: u32, master: u32, next: u32, lives: bool }
impl Ended {
    /// For `n` mounts.
    pub fn new(n: usize) -> Result<Self, i32> { Ok(Ended { all: Pages::new(), heads: Heads::new(n)? }) }
    fn find(&self, group: u32) -> Option<usize> {
        let mut k = if group == 0 { NO } else { self.heads.get(group) };
        while k != NO && self.all[k as usize].group != group { k = self.all[k as usize].next; }
        (k != NO).then_some(k as usize)
    }
    pub fn add(&mut self, m: &Mnt) -> Result<(), i32> {
        if m.group == 0 || self.find(m.group).is_some() { return Ok(()); }
        let k = self.all.len() as u32;
        self.all.push(End { group: m.group, master: m.master, next: self.heads.get(m.group), lives: false })?;
        *self.heads.at(m.group) = k;
        Ok(())
    }
    /// The group from which the slaves of `k` receive when it has ended.
    fn above(&self, k: usize) -> Option<usize> { self.find(self.all[k].master).filter(|&k| !self.all[k].lives) }
    /// The mounts have left. Allocates nothing.
    pub fn end(mut self, g: &mut BTreeMap<NsId, MntNs>) {
        let n = self.all.len();
        if n == 0 { return; }
        for m in g.values().flat_map(|t| &t.mnts) { if let Some(k) = self.find(m.group) { self.all[k].lives = true; } }
        // The master of one that ended may have ended, too.
        for k in 0..n {
            if self.all[k].lives { continue; }
            let mut top = k;
            for _ in 0..n { match self.above(top) { Some(a) => top = a, None => break } }
            let (to, mut k) = (self.all[top].master, k);
            while k != top {
                let Some(a) = self.above(k) else { break };
                self.all[k].master = to;
                k = a;
            }
        }
        for m in g.values_mut().flat_map(|t| &mut t.mnts) {
            if let Some(k) = self.find(m.master) { if !self.all[k].lives { m.master = self.all[k].master; } }
        }
    }
}
