//! Mount propagation between the trees, as in Linux `fs/pnode.c`: what is mounted on or unmounted from a shared mount is so on its
//! peers and on the slaves of these, too. Only with `vfs.mnttree=1`; without it the trees just record the groups.
//!
//! A peer group is a number: `Mnt::group` has that of its own group, `Mnt::master` that of the one it receives from. All trees are
//! in one table, so a change of several of them is one step under its lock: first all that can fail, then the change. Memory for
//! long lists is taken without the lock ([`Room`]), and the step starts again.

use super::*;

type Trees = BTreeMap<NsId, MntNs>;

pub fn on() -> bool { sched::ns::first_mntns() != 0 }

/// Ids and room in the trees, for [`attach`].
pub(super) struct Room { first: u32, ids: usize, spare: Vec<(NsId, Vec<Mnt>)>, want: usize, needs: Vec<(NsId, usize)> }
impl Room {
    pub(super) const fn new() -> Self { Room { first: 0, ids: 0, spare: Vec::new(), want: 0, needs: Vec::new() } }
    /// What [`attach`] found missing. Without locks.
    pub(super) fn grow(&mut self) -> Result<(), i32> {
        if self.want > self.ids {
            self.ids = self.want + self.want / 2;
            self.first = alloc_mnt_ids(self.ids);
        }
        for (ns, len) in core::mem::take(&mut self.needs) {
            let v = grown(len)?;
            match self.spare.iter_mut().find(|s| s.0 == ns) { Some(s) => s.1 = v, None => push(&mut self.spare, (ns, v))? }
        }
        Ok(())
    }
}

/// A peer group that a change reaches, and the groups and masters of the mounts that its members get.
struct Level { group: u32, groups: Vec<u32>, masters: Vec<u32> }
/// A mount that a change reaches, by its group (`slave`: as a slave of that one, without a group of its own).
struct Recv { ns: NsId, id: u32, mp: Box<[u8]>, level: usize, slave: bool }

/// Numbers for new peer groups in one step under the lock of the trees: as on Linux the lowest ones, from 1, that no mount has as its
/// group or its master.
struct Groups { used: Vec<u32>, i: usize, next: u32 }
impl Groups {
    const fn new() -> Self { Groups { used: Vec::new(), i: 0, next: 0 } }
    /// `held`: the mounts that are not in their tree for the moment.
    fn next(&mut self, g: &Trees, held: &[Mnt]) -> u32 {
        if self.next == 0 {
            let all = || g.values().flat_map(|t| t.mnts.iter()).chain(held).flat_map(|m| [m.group, m.master]).filter(|&n| n != 0);
            self.next = 1;
            // Without memory for the list: one above all of them.
            if self.used.try_reserve_exact(all().count()).is_ok() { self.used.extend(all()); self.used.sort_unstable(); } else { self.next = all().max().unwrap_or(0).saturating_add(1); }
        }
        while let Some(&u) = self.used.get(self.i).filter(|&&u| u <= self.next) { self.next += (u == self.next) as u32; self.i += 1; }
        self.next += 1;
        self.next - 1
    }
}
fn list<T>(it: impl ExactSizeIterator<Item = T>) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(it.len()).map_err(|_| -12)?;
    v.extend(it);
    Ok(v)
}

/// The backing path of the place `mp` on the mount `p`. None when its directory left the mount.
fn place(p: &Mnt, mp: &[u8]) -> Result<Option<Box<[u8]>>, i32> {
    if moves::is_out(mp) { return Ok(None); }
    try_join(&p.root, if mp == b"/" { b"" } else { mp }).map(Some)
}
/// The mount point on `m` that is the backing path `at`, if `m` shows it.
fn shows<'a>(m: &Mnt, at: &'a [u8]) -> Option<&'a [u8]> {
    if !under(at, &m.root) || (is_sb_path(at) && !is_sb_path(&m.root)) { return None; }
    let rest = if &*m.root == b"/" { at } else { &at[m.root.len()..] };
    Some(if rest.is_empty() { b"/" } else { rest })
}

/// All mounts but `skip` that a change at the backing path `at` on a mount of `from`'s group reaches: its peers, and the slaves of
/// every group reached with their peers. (A mount that does not show the place is left out, not what receives from it.)
fn receivers(g: &Trees, from: Level, sb: SbId, at: &[u8], skip: &[u32], mut new: impl FnMut() -> u32) -> Result<(Vec<Level>, Vec<Recv>), i32> {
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

/// The mounts `s`, of which `s[top]` has its new parent and mount point in the tree `ns`, are about to be attached there. When the
/// parent is shared they get peer groups, and copies of them appear wherever they have to. True: that is done, and the tree has
/// room for `own` more mounts; the caller attaches `s` and cannot fail any more. False: nothing is changed, and it has to
/// [`Room::grow`] without the lock and try again.
pub(super) fn attach(g: &mut Trees, ns: NsId, s: &mut [Mnt], top: usize, own: usize, room: &mut Room) -> Result<bool, i32> {
    let n = g.get(&ns).ok_or(-22)?;
    let owner = n.owner_user;
    let p = n.mnts.iter().find(|m| m.id == s[top].parent).ok_or(-22)?;
    if p.group == 0 { return Ok(true); }
    if s.iter().any(|m| m.unbindable) { return Err(-22); }
    let mut skip = list(s.iter().map(|m| m.id))?;
    push(&mut skip, p.id)?;
    let (mut ids, all) = (Groups::new(), &*g);
    let mut new = || ids.next(all, s);
    let from = Level { group: p.group, groups: list(s.iter().map(|m| if m.group != 0 { m.group } else { new() }))?, masters: list(s.iter().map(|m| m.master))? };
    let (levels, recv) = match place(p, &s[top].mp)? { Some(at) => receivers(all, from, p.sb, &at, &skip, new)?, None => return Err(-2) };

    // Room for everything.
    let n = recv.len() * s.len();
    if n > mnt_max() { return Err(-28); }
    let mut per: Vec<(NsId, usize)> = Vec::new();
    push(&mut per, (ns, own))?;
    for r in &recv { match per.iter_mut().find(|p| p.0 == r.ns) { Some(p) => p.1 += s.len(), None => push(&mut per, (r.ns, s.len()))? } }
    let mut ok = room.ids >= n;
    room.needs.clear();
    for &(ns, add) in &per {
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        if t.len() + add > mnt_max() { return Err(-28); }
        let mut none = Vec::new();
        let spare = room.spare.iter_mut().find(|s| s.0 == ns).map_or(&mut none, |s| &mut s.1);
        if !fits(t, spare, add) { ok = false; push(&mut room.needs, (ns, t.len() + add))?; }
    }
    if !ok { room.want = n; return Ok(false); }

    // The copies, and the mounts that stand where they go: these stay on top.
    let mut copies: Vec<(NsId, Mnt)> = Vec::new();
    copies.try_reserve_exact(n).map_err(|_| -12)?;
    let mut lifted: Vec<(NsId, u32, u32, Box<[u8]>)> = Vec::new();
    let on = list(s.iter().map(|m| s.iter().position(|x| x.id == m.parent).unwrap_or(top) as u32))?;
    let (tip, made) = (top_of(s, top) as u32, if n > 0 { made_now(1) } else { 0 });
    for (i, r) in recv.iter().enumerate() {
        let base = room.first + (i * s.len()) as u32;
        let (lv, tree) = (&levels[r.level], &g[&r.ns]);
        for (k, m) in s.iter().enumerate() {
            let mut c = m.try_clone()?;
            (c.id, c.made, c.parent) = (base + k as u32, made, base + on[k]);
            (c.group, c.master) = if r.slave { (0, lv.groups[k]) } else { (lv.groups[k], lv.masters[k]) };
            // Another user namespace may not take apart or change what it gets, only take it away as a whole.
            if tree.owner_user != owner { c.locked |= LOCK_MNT | LOCK_ATIME | (c.flags & 0x0f); }
            if k == top {
                (c.parent, c.mp) = (r.id, boxed(&r.mp)?);
                c.locked &= !LOCK_MNT;
                c.over_root &= &*r.mp == b"/";
            }
            copies.push((r.ns, c));
        }
        for q in tree.mnts.iter().filter(|q| q.parent == r.id && q.mp == r.mp) { push(&mut lifted, (r.ns, q.id, base + tip, boxed(b"/")?))?; }
    }

    // Nothing fails from here on.
    for (ns, id, parent, mp) in lifted {
        if let Some(q) = g.get_mut(&ns).and_then(|t| t.mnts.iter_mut().find(|m| m.id == id)) { (q.parent, q.mp) = (parent, mp); }
    }
    for (to, c) in copies {
        let Some(t) = g.get_mut(&to) else { continue };
        if c.over_root && (c.id - room.first) as usize % s.len() == top { carry(&mut t.mnts, c.parent, c.id); }
        sb_get(c.sb);
        t.mnts.push(c);
    }
    for (m, &gr) in s.iter_mut().zip(&levels[0].groups) { m.group = gr; }
    for &(to, _) in &per {
        // A copy may stand at a place where a tmpfs is always nosuid, though the original does not.
        if let Some(t) = g.get_mut(&to) { set_always_nosuid(&mut t.mnts); }
        changed(g, to);
        moves::also(ns, to);
    }
    Ok(true)
}

/// For those who poll the list of mounts: the syscall wakes them.
/// And for a copy of the tree that is being made: it would miss this.
fn changed(g: &mut Trees, ns: NsId) {
    if let Some(t) = g.get_mut(&ns) { t.seq += 1; }
    sched::ns::mnt_event(ns);
}

/// The mounts that go when the one with `id` in `ns` is unmounted (`all`: with all below it): itself first, and those at the same place
/// of whatever receives from its parent. One of these with other mounts on it stays, except when they are on its root.
fn leaving(g: &Trees, ns: NsId, id: u32, all: bool) -> Result<Vec<(NsId, u32)>, i32> {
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

/// A mount that an umount would take.
/// `at` is empty when it is covered.
pub struct Leaving { pub ns: NsId, pub id: u32, pub at: Vec<u8>, pub made: u64 }
/// What umount2 of `target` without MNT_DETACH would take, and the superblock that nobody would have any more then, if it is one of
/// the mount there. None for a mount [`umount`] refuses with EINVAL.
pub fn umount_asks(ns: NsId, target: &[u8]) -> Result<Option<(Vec<Leaving>, Option<SbId>)>, i32> {
    let g = NS.lock();
    let t = &g.get(&ns).ok_or(-22)?.mnts;
    let Some((i, _)) = walk_idx(t, target).filter(|&(i, off)| at_mount(target, off) && t[i].parent != 0 && t[i].locked & LOCK_MNT == 0) else { return Ok(None) };
    let sb = t[i].sb;
    let (mut v, mut of) = (Vec::new(), 0);
    for (ns, id) in leaving(&g, ns, t[i].id, false)? {
        let t = &g[&ns].mnts;
        let Some(k) = t.iter().position(|m| m.id == id) else { continue };
        of += (t[k].sb == sb) as u32;
        // Whoever is at its path is in another mount when one covers it.
        let at = ns_mountpoint(t, k);
        let shown = walk_idx(t, &at).is_some_and(|(i, _)| i == k);
        push(&mut v, Leaving { ns, id, at: if shown { at } else { Vec::new() }, made: t[k].made })?;
    }
    Ok(Some((v, (sb != 0 && sb_refs(sb) == Some(of)).then_some(sb))))
}

/// [`super::umount`] with propagation. `asked`: only while these are the mounts that go.
pub fn umount(ns: NsId, target: &[u8], detach: bool, asked: Option<&[Leaving]>) -> Result<(), i32> {
    if !gone_room(16) { return Err(-12); }
    let _run = sched::ksync::must_finish(); // the mounts are gone before their superblocks are
    let (dead, sbs) = {
        let mut g = NS.edit();
        let t = &g.get(&ns).ok_or(-22)?.mnts;
        let (i, off) = walk_idx(t, target).ok_or(-22)?;
        let m = &t[i];
        if !at_mount(target, off) || m.parent == 0 || m.locked & LOCK_MNT != 0 { return Err(-22); }
        if !detach && t.iter().any(|c| c.parent == m.id && !(m.over_root && carried(c))) { return Err(-16); }
        let id = m.id;
        let set = leaving(&g, ns, id, detach)?;
        if asked.is_some_and(|a| a.len() != set.len() || a.iter().zip(&set).any(|(a, s)| (a.ns, a.id) != *s)) { return Err(UMOUNT_OTHER); }
        remove(&mut g, &set)?
    };
    for sb in sbs { sb_put(sb); }
    drop(dead);
    orphan_mark_dirty();
    Ok(())
}

/// Take the mounts `set` off their trees: they, and their superblocks, which the caller gives back without the lock.
fn remove(g: &mut Trees, set: &[(NsId, u32)]) -> Result<(Vec<Mnt>, Vec<SbId>), i32> {
    let (mut dead, mut sbs, mut gone, mut ended) = (Vec::new(), Vec::new(), Pages::new(), Vec::new());
    if !gone.reserve(set.len()) { return Err(-12); }
    dead.try_reserve_exact(set.len()).map_err(|_| -12)?;
    for &(ns, id) in set {
        let t = &g[&ns].mnts;
        let Some(m) = t.iter().find(|m| m.id == id) else { continue };
        push(&mut sbs, m.sb)?;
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
    Ok((dead, sbs))
}

/// Mounts with these (group, master) went or left their groups: the slaves of a group without members receive from its master.
pub(super) fn end_groups(g: &mut Trees, was: &[(u32, u32)]) {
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

/// The namespace with the mounts `t` ended.
pub(super) fn ended(g: &mut Trees, t: &[Mnt]) {
    if let Ok(was) = list(t.iter().map(|m| (m.group, m.master))) { end_groups(g, &was); }
}

/// [`super::move_mnt`] with propagation.
pub(super) fn move_mnt(ns: NsId, src: &[u8], dst: &[u8]) -> Result<(), i32> {
    let mut room = Room::new();
    let mut s: Vec<Mnt> = Vec::new();
    let mut at: Vec<usize> = Vec::new();
    loop {
        let mut g = lock_tree(ns, 0)?;
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        let (si, soff) = walk_idx(t, src).ok_or(-2)?;
        if !at_mount(src, soff) { return Err(-22); }
        if t[si].parent == 0 || t[si].over_root || t[si].locked & LOCK_MNT != 0 { return Err(-22); }
        if t.iter().any(|p| p.id == t[si].parent && p.group != 0) { return Err(-22); }
        let (sid, mut below) = (t[si].id, descendants(t, t[si].id)?);
        let (di, _) = walk_idx(t, dst).ok_or(-2)?;
        if di == si || below.contains(&di) { return Err(-40); }
        let (parent, mp) = attach_point(t, dst)?;
        let n = below.len() + 1;
        if s.capacity() < n || at.capacity() < n {
            drop(g);
            (s, at) = (grown(n)?, grown(n)?);
            continue;
        }
        // Out of the tree while it is attached, as if it were new.
        below.push(si);
        below.sort_unstable();
        at.clear();
        at.extend_from_slice(&below);
        for &i in at.iter().rev() { s.push(t.remove(i)); }
        s.reverse();
        let top = s.iter().position(|m| m.id == sid).unwrap_or(0);
        let was = (s[top].parent, core::mem::replace(&mut s[top].mp, mp));
        s[top].parent = parent;
        let r = attach(&mut g, ns, &mut s, top, n, &mut room);
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        if r == Ok(true) { t.append(&mut s); set_always_nosuid(t); return Ok(()); }
        (s[top].parent, s[top].mp) = was;
        for (&i, m) in at.iter().zip(s.drain(..)) { t.insert(i, m); }
        drop(g);
        r?;
        room.grow()?;
    }
}

/// mount(2) MS_SHARED and the like for the mount on top at a path, or with an id (`rec`: and all below it).
pub(super) fn set(ns: NsId, at: Result<&[u8], u32>, mode: usize, rec: bool) -> Result<(), i32> {
    let mut g = NS.edit();
    let t = &g.get(&ns).ok_or(-22)?.mnts;
    let i = match at {
        Ok(path) => walk_idx(t, path).filter(|&(_, off)| at_mount(path, off)).map(|x| x.0),
        Err(id) => t.iter().position(|m| m.id == id),
    }.ok_or(-22)?;
    let mut ids = Vec::new();
    push(&mut ids, t[i].id)?;
    if rec { for k in descendants(t, t[i].id)? { push(&mut ids, t[k].id)?; } }
    change(&mut g, ns, &ids, mode);
    Ok(())
}
fn change(g: &mut Trees, ns: NsId, ids: &[u32], mode: usize) {
    let mut new = Groups::new();
    for &id in ids {
        let Some((gr, master)) = g.get(&ns).and_then(|t| t.mnts.iter().find(|m| m.id == id)).map(|m| (m.group, m.master)) else { continue };
        let alone = gr != 0 && !g.values().any(|t| t.mnts.iter().any(|m| m.group == gr && m.id != id));
        let to = match mode {
            MS_SHARED => (if gr != 0 { gr } else { new.next(g, &[]) }, master, false),
            // The last one of its group has nobody to receive from but the master it had.
            MS_SLAVE => (0, if gr != 0 && !alone { gr } else { master }, false),
            _ => (0, 0, mode == MS_UNBINDABLE),
        };
        if let Some(m) = g.get_mut(&ns).and_then(|t| t.mnts.iter_mut().find(|m| m.id == id)) { (m.group, m.master, m.unbindable) = to; }
        if alone && to.0 == 0 { end_groups(g, &[(gr, master)]); }
    }
    if let Some(t) = g.get_mut(&ns) { t.seq += 1; }
}

/// Rows for [`super::selftest`], on trees that nobody else sees.
pub(super) fn selftest(out: &mut Vec<(&'static str, bool)>) {
    const A: NsId = 0xFFF0; // the caller's tree has the ids 1 to 8, too
    const B: NsId = 0xFFF1;
    const OWNER: NsId = 0xFFF2;
    let mk = |id, parent, mp: &[u8], root: &[u8], group, master| {
        let mut m = super::mk(id, parent, mp, root, 0).expect("mntselftest");
        (m.group, m.master) = (group, master);
        m
    };
    let shows = |g: &Trees, ns: NsId, p: &[u8], want: &[u8]| walk(&g[&ns].mnts, p).is_some_and(|x| x.backing == want);
    let at = |g: &Trees, ns: NsId, p: &[u8]| walk_idx(&g[&ns].mnts, p).filter(|x| x.1 == p.len()).map(|x| x.0);
    // Mounts `root` at `dst` of A.
    let put = |g: &mut Trees, dst: &[u8], root: &[u8]| -> Result<(), i32> {
        let (parent, mp) = attach_point(&g[&A].mnts, dst)?;
        let mut m = super::mk(alloc_mnt_ids(1), parent, &mp, root, 0)?;
        let mut room = Room::new();
        while !attach(g, A, core::slice::from_mut(&mut m), 0, 1, &mut room)? { room.grow()?; }
        g.get_mut(&A).ok_or(-22)?.mnts.push(m);
        Ok(())
    };
    let take = |g: &mut Trees, p: &[u8], all: bool| -> Result<usize, i32> {
        let id = at(g, A, p).map(|i| g[&A].mnts[i].id).ok_or(-22)?;
        let set = leaving(g, A, id, all)?;
        remove(g, &set).map(|x| x.0.len())
    };
    // Shared mounts at /x and /y of A; in B a peer at /p, a slave at /s, and one that is slave and shared at /t with a slave of it at
    // /u; /q shows only what is below `sub`.
    let trees = |owner: NsId| {
        let mut g = Trees::new();
        g.insert(A, MntNs { owner_user: 0, mnts: alloc::vec![mk(1, 0, b"/", b"/", 0, 0), mk(2, 1, b"/x", b"/v", 900, 0), mk(3, 1, b"/y", b"/v", 900, 0)], seq: 0 });
        g.insert(B, MntNs { owner_user: owner, mnts: alloc::vec![mk(4, 0, b"/", b"/", 0, 0), mk(5, 4, b"/p", b"/v", 900, 0), mk(6, 4, b"/s", b"/v", 0, 900),
            mk(7, 4, b"/t", b"/v", 901, 900), mk(8, 4, b"/u", b"/v", 0, 901), mk(9, 4, b"/q", b"/v/sub", 900, 0)], seq: 0 });
        g
    };
    let mut g = trees(0);
    let ok = put(&mut g, b"/x/m", b"/new").is_ok();
    let of = |g: &Trees, ns: NsId, p: &[u8]| at(g, ns, p).map_or((0, 0), |i| (g[&ns].mnts[i].group, g[&ns].mnts[i].master));
    let (x, t) = (of(&g, A, b"/x/m"), of(&g, B, b"/t/m"));
    out.push(("prop_peers", ok && shows(&g, A, b"/y/m/f", b"/new/f") && shows(&g, B, b"/p/m/f", b"/new/f") && x.0 != 0 && of(&g, A, b"/y/m") == x && of(&g, B, b"/p/m") == x));
    out.push(("prop_slave", of(&g, B, b"/s/m") == (0, x.0)));
    out.push(("prop_shared_slave", t.0 != 0 && t.0 != x.0 && t.1 == x.0 && of(&g, B, b"/u/m") == (0, t.0)));
    out.push(("prop_not_shown", shows(&g, B, b"/q/m", b"/v/sub/m") && put(&mut g, b"/x/sub/k", b"/k").is_ok() && shows(&g, B, b"/q/k", b"/k")));
    out.push(("prop_umount", take(&mut g, b"/y/m", false) == Ok(6) && shows(&g, A, b"/x/m", b"/v/m") && shows(&g, B, b"/u/m", b"/v/m")));
    // What a receiver has at the place stays on top, and is there alone afterwards.
    let mut g = trees(0);
    g.get_mut(&B).expect("mntselftest").mnts.push(mk(10, 6, b"/m", b"/own", 0, 0));
    let ok = put(&mut g, b"/x/m", b"/new").is_ok() && shows(&g, B, b"/s/m", b"/own") && g[&B].mnts.iter().any(|m| m.parent == 6 && &*m.root == b"/new");
    out.push(("prop_beneath", ok && take(&mut g, b"/x/m", false) == Ok(6) && shows(&g, B, b"/s/m", b"/own") && g[&B].mnts.iter().any(|m| m.id == 10 && m.parent == 6)));
    // A copy with a mount of its own on it stays.
    let mut g = trees(0);
    let ok = put(&mut g, b"/x/m", b"/new").is_ok();
    let s = at(&g, B, b"/s/m").map_or(0, |i| g[&B].mnts[i].id);
    g.get_mut(&B).expect("mntselftest").mnts.push(mk(10, s, b"/d", b"/own", 0, 0));
    out.push(("prop_used_copy", ok && take(&mut g, b"/x/m", false) == Ok(5) && shows(&g, B, b"/s/m/d", b"/own") && shows(&g, B, b"/p/m", b"/v/m")));
    // Another owner gets it locked but may unmount it; a mount that was locked there stays.
    let mut g = trees(OWNER);
    let ok = put(&mut g, b"/x/m", b"/new").is_ok();
    let own = at(&g, B, b"/s/m").is_some_and(|i| g[&B].mnts[i].locked & (LOCK_MNT | LOCK_ATIME) == LOCK_ATIME);
    if let Some(m) = g.get_mut(&B).and_then(|t| t.mnts.iter_mut().find(|m| m.parent == 5)) { m.locked |= LOCK_MNT; }
    out.push(("prop_other_owner", ok && own && take(&mut g, b"/x/m", false) == Ok(5) && shows(&g, B, b"/p/m", b"/new")));
    // A lazy umount takes the copies of all below it.
    let mut g = trees(0);
    let ok = put(&mut g, b"/x/m", b"/new").is_ok() && put(&mut g, b"/x/m/n", b"/n").is_ok() && shows(&g, B, b"/u/m/n", b"/n");
    out.push(("prop_detach", ok && take(&mut g, b"/x/m", true) == Ok(12) && g[&A].mnts.len() == 3 && g[&B].mnts.len() == 6));
    // The last mount of the group 901 goes: its slave receives from the group above.
    let mut g = trees(0);
    change(&mut g, B, &[7], MS_PRIVATE);
    let up = g[&B].mnts[4].master == 900;
    change(&mut g, B, &[5], MS_SLAVE);
    out.push(("prop_change", up && (g[&B].mnts[1].group, g[&B].mnts[1].master) == (0, 900) && put(&mut g, b"/y/m", b"/new").is_ok()
        && shows(&g, B, b"/u/m", b"/new") && shows(&g, B, b"/p/m", b"/new") && shows(&g, B, b"/t/m", b"/v/m")));
    // The lowest numbers that nobody has, a master counts too, and what is not in a tree at the moment.
    let mut g = Trees::new();
    g.insert(A, MntNs { owner_user: 0, mnts: alloc::vec![mk(1, 0, b"/", b"/", 1, 0), mk(2, 1, b"/x", b"/v", 0, 3), mk(3, 1, b"/y", b"/v", 1, 0)], seq: 0 });
    let mut ids = Groups::new();
    let held = [mk(4, 1, b"/z", b"/v", 4, 0)];
    out.push(("prop_lowest_group", [(); 3].map(|_| ids.next(&g, &held)) == [2, 5, 6]));
    change(&mut g, A, &[1, 3], MS_PRIVATE);
    change(&mut g, A, &[3, 1], MS_SHARED);
    out.push(("prop_group_again", (g[&A].mnts[2].group, g[&A].mnts[0].group) == (1, 2)));
}
