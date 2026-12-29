//! Mount namespaces: the per-namespace mount tree, the superblock registry
//! and the symlink-scan interface (lane M0, design-mntns.md).
//!
//! Coordinates. A *namespace path* is a lexical absolute path in a task's
//! mount namespace (what root, cwd, `..` and getcwd work on). A *backing
//! path* is a path in the single global space the VFS serves. Superblock
//! instances created by a mount (tmpfs, devpts, mqueue, overlay, cgroup2)
//! get their own backing root under the hidden prefix [`SB_ROOT`].
//!
//! NsId 0 (the init namespace) is the identity: its table is [`ns0`] (the
//! former alias.rs), and boot, chroot, the Firefox void root and every ns-0
//! lookup keep exactly their old code path. Only tasks whose mount
//! namespace is not 0 use the tree below.
//!
//! Published interfaces for later lanes:
//!  * superblocks: [`sb_create`], [`sb_get`], [`sb_put`], [`sb_root`], [`sb_count`]
//!  * symlink scan: [`register_linkscan`] / [`linkscan`] (see [`LinkScan`])
//!  * per-namespace trees: [`copy`], [`translate`], [`reverse`], [`release`]
//!  * path context for the VFS chokepoint: [`callctx_set`] / [`callctx_get`]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::room::{boxed, copy as copied, fits, grown, lock_room, push};
use fscore::text::Text;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;
use sched::ns::NsId;

pub use ns0::under;

/// Hidden backing prefix of every superblock instance. No ns-0 path reaches
/// it (`resolve_ns` answers ENOENT) and it is not listed in `/`.
pub const SB_ROOT: &[u8] = b"/.leandros-sb";
/// Doors to volumes that are mounted more than once, `<port>-<n>` ([`crate::open_door`]).
pub use fscore::registry::DOORS;
#[inline] pub fn is_door_path(p: &[u8]) -> bool { p.starts_with(DOORS.as_bytes()) }
/// Is `p` a door itself, the root of the volume behind it?
pub fn is_door(p: &[u8]) -> bool { p.strip_prefix(DOORS.as_bytes()).is_some_and(|r| !r.contains(&b'/')) }

pub const MNT_RDONLY: u8 = 1;
pub const MNT_NOSUID: u8 = 2;
pub const MNT_NODEV: u8 = 4;
pub const MNT_NOEXEC: u8 = 8;
pub const MNT_NOATIME: u8 = 16;
pub const MNT_NODIRATIME: u8 = 32;
/// MS_NOSYMFOLLOW: a symbolic link on the mount is not followed (ELOOP); readlink works.
pub const MNT_NOSYMFOLLOW: u8 = 64;
pub const MNT_STRICTATIME: u8 = 128;
/// The access-time mode. No bit: relatime.
pub const MNT_ATIME: u8 = MNT_NOATIME | MNT_NODIRATIME | MNT_STRICTATIME;
/// `Mnt::locked` bit: the mount itself is locked (cannot be umounted).
pub const LOCK_MNT: u8 = 0x80;
/// `Mnt::locked` bit: the access-time mode may not change (Linux `MNT_LOCK_ATIME`). The low four bits lock ro, nosuid, nodev and
/// noexec; nosymfollow is never locked.
const LOCK_ATIME: u8 = 0x40;
// MNT_LOCK_{RDONLY,NOSUID,NODEV,NOEXEC,ATIME} reuse the low flag bits.

pub type SbId = u32;

pub struct Mnt {
    /// mountinfo id, unique among all mount namespaces; never 0. Used again some day, so it does not say which mount is newer:
    /// the place in `MntNs::mnts` does.
    pub id: u32,
    /// The shared count when the mount was made, plus one, for `sched::cwd_or_root_in`; 0: from boot. A copy for a new namespace
    /// keeps it, as its tasks keep their cwds.
    pub made: u64,
    /// Parent mount id; 0 = this namespace's root mount.
    pub parent: u32,
    /// Mountpoint relative to the parent's root; `/` = stacked on the
    /// parent's root (overmount).
    pub mp: Box<[u8]>,
    /// Backing path of this mount's root (a directory, or a file for file binds).
    pub root: Box<[u8]>,
    pub sb: SbId,
    pub flags: u8,
    pub locked: u8,
    pub group: u32,
    pub master: u32,
    pub unbindable: bool,
    /// Mounted on `/` of the first tree: the mounts of [`CARRIED`] came along from the one below, and go back to it.
    pub over_root: bool,
    pub fstype: &'static str,
    pub device: Box<[u8]>,
    pub opts: Box<[u8]>,
    /// mntiso-bindpin (D5): `(st_dev, st_ino)` of a bind mount's root as it was
    /// when the bind was made; `None` for mounts that are not pinned.
    pub pin: Option<(u64, u64)>,
    /// `VFS_NAME_GEN` value at which `pin` was last verified.
    pub vgen: u64,
}

impl Mnt {
    /// The `st_dev` of its root, for mountinfo.
    fn dev(&self) -> u64 { sb_dev(self.sb).or_else(|| crate::dev_of_backing(&self.root)).unwrap_or(self.id as u64) }
    /// A copy, or ENOMEM (this runs under the namespace lock, where the heap cannot wait).
    fn try_clone(&self) -> Result<Mnt, i32> {
        Ok(Mnt { id: self.id, made: self.made, parent: self.parent, mp: boxed(&self.mp)?, root: boxed(&self.root)?, sb: self.sb,
              flags: self.flags, locked: self.locked, group: self.group, master: self.master,
              unbindable: self.unbindable, over_root: self.over_root, fstype: self.fstype, device: boxed(&self.device)?, opts: boxed(&self.opts)?, pin: self.pin, vgen: self.vgen })
    }
}

impl Mnt {
    /// Do the locked flags let the mount have the flags `new` (Linux `can_change_locked_flags`)?
    fn may_get(&self, new: u8) -> bool {
        self.locked & 0x0f & !new == 0 && (self.locked & LOCK_ATIME == 0 || (self.flags ^ new) & MNT_ATIME == 0)
    }
}

pub struct MntNs {
    pub owner_user: NsId,
    /// In the order they were attached.
    pub mnts: Vec<Mnt>,
    pub seq: u64,
}

/// Leaf lock: never held across sched or port calls.
static NS: Table = Table { m: Mutex::new(BTreeMap::new()), gen: core::sync::atomic::AtomicU64::new(0) };
/// The mount trees, and a count of the changes to them.
struct Table { m: Mutex<BTreeMap<NsId, MntNs>>, gen: core::sync::atomic::AtomicU64 }
/// The table to look at.
struct View(spin::MutexGuard<'static, BTreeMap<NsId, MntNs>>);
impl core::ops::Deref for View { type Target = BTreeMap<NsId, MntNs>; fn deref(&self) -> &Self::Target { &self.0 } }
type Edit = spin::MutexGuard<'static, BTreeMap<NsId, MntNs>>;
impl Table {
    fn lock(&'static self) -> View { View(self.m.lock()) }
    /// To change where mounts are.
    fn edit(&'static self) -> Edit { let g = self.m.lock(); self.touch(); g }
    /// To change something else.
    fn edit_pins(&'static self) -> Edit { self.m.lock() }
    /// (A reader compares [`Table::gen`] under the lock.)
    fn touch(&self) { self.gen.fetch_add(1, Ordering::SeqCst); }
    fn gen(&self) -> u64 { self.gen.load(Ordering::SeqCst) }
}
/// Counts the changes to the trees of the mount namespaces.
pub fn trees_gen() -> u64 { NS.gen() }
mod index;
mod pages;
use pages::Pages;
pub mod moves;
pub mod prop;

/// Lock the trees with room for `n` more mounts in the one of `ns`: ENOSPC at its limit, ENOMEM when the room cannot be had. The memory
/// is taken without the lock. EBUSY: see [`moves::outdated`].
fn lock_tree(ns: NsId, n: usize) -> Result<Edit, i32> {
    let mut spare = Vec::new();
    loop {
        let mut g = NS.edit_pins();
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        if t.len() + n > mnt_max() { return Err(-28); }
        if fits(t, &mut spare, n) {
            NS.touch();
            if moves::outdated() { return Err(-16); }
            return Ok(g);
        }
        let want = t.len() + n;
        drop(g);
        spare = grown(want)?;
    }
}

/// Lock the trees; an empty list with room for one number per mount of `ns`, whose memory is taken without the lock.
fn lock_order(ns: NsId) -> Option<(View, Vec<u32>)> {
    let mut v = Vec::new();
    loop {
        let g = NS.lock();
        let n = g.get(&ns)?.mnts.len();
        if v.capacity() >= n { return Some((g, v)); }
        drop(g);
        v = grown(n).ok()?;
    }
}

/// What `sched::cwd_or_root_in` wants to know of the mount `id` of `ns`.
pub fn made(ns: NsId, id: u32) -> u64 { NS.lock().get(&ns).and_then(|s| s.mnts.iter().find(|m| m.id == id)).map_or(0, |m| m.made) }
/// Is a file mapped that was opened through a mount of a mount namespace with an id in `first..first + n`? Set by the kernel.
pub static MAPPED: spin::Once<fn(u32, u32) -> bool> = spin::Once::new();
/// `n` (at most a tree of mounts) consecutive new mount ids: the first. None that a mount, an open file or a mapping still has.
/// Call it without locks.
pub fn alloc_mnt_ids(n: usize) -> u32 {
    static IDS: fscore::sbid::Round = fscore::sbid::Round::new(0x7fff_fff0);
    IDS.run(n.max(1) as u32, |first, n| {
        let is = |id: u32| id.wrapping_sub(first) < n;
        // One lock after the other: the last question takes address spaces.
        let mount = { let g = NS.lock(); g.values().any(|s| s.mnts.iter().any(|m| is(m.id))) };
        mount || crate::ofd::opened_in_ns(is) || MAPPED.get().map_or(false, |f| f(first, n))
    })
}
fn made_now(n: usize) -> u64 { sched::mount_ids(n) + 1 }

/// Result of a tree walk.
pub struct Xlat {
    pub backing: Vec<u8>,
    pub mnt_id: u32,
    /// Length of the namespace-path prefix that names the final mount point.
    pub ns_prefix_len: usize,
    pub flags: u8,
}

fn root_idx(t: &[Mnt]) -> Option<usize> { t.iter().position(|m| m.parent == 0) }

/// Follow overmounts (children with `mp == "/"`, newest wins) from `cur`.
fn top_of(t: &[Mnt], mut cur: usize) -> usize {
    loop {
        let id = t[cur].id;
        match t.iter().enumerate().filter(|(_, m)| m.parent == id && &*m.mp == b"/").last() {
            Some((i, _)) => cur = i,
            None => return cur,
        }
    }
}

fn join(root: &[u8], rem: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(root.len() + rem.len() + 1);
    join_to(&mut v, root, rem);
    v
}
fn join_to(v: &mut Vec<u8>, root: &[u8], rem: &[u8]) {
    if root == b"/" { if rem.is_empty() { v.push(b'/'); } else { v.extend_from_slice(rem); } }
    else { v.extend_from_slice(root); v.extend_from_slice(rem); }
}
/// [`join`], or ENOMEM.
fn try_join(root: &[u8], rem: &[u8]) -> Result<Box<[u8]>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(root.len() + rem.len() + 1).map_err(|_| -12)?;
    join_to(&mut v, root, rem);
    boxed(&v)
}

/// The mount on mount `id` that the path `rem` enters first. A mount point further down in the same mount is covered by it:
/// had it been made later, it would be on the mount that is entered. Of two on one place the later one, by the order of the table.
fn next_mount<'a>(t: &'a [Mnt], id: u32, rem: &[u8]) -> Option<(usize, &'a Mnt)> {
    t.iter().enumerate()
        .filter(|(_, m)| m.parent == id && &*m.mp != b"/" && under(rem, &m.mp) && !moves::is_out(&m.mp))
        .min_by_key(|(i, m)| (m.mp.len(), core::cmp::Reverse(*i)))
}

fn walk(t: &[Mnt], path: &[u8]) -> Option<Xlat> {
    let mut cur = top_of(t, root_idx(t)?);
    let mut rem: &[u8] = path;
    let mut consumed = 0usize;
    for _ in 0..256 {
        let id = t[cur].id;
        let best = next_mount(t, id, rem);
        match best {
            Some((i, m)) => { consumed += m.mp.len(); rem = &rem[m.mp.len()..]; cur = top_of(t, i); }
            None => break,
        }
    }
    let m = &t[cur];
    // The root path "/" of the walked mount (rem == "/" when nothing was
    // consumed): the mount's own root, not root + "/", so a descriptor opened
    // on a tmpfs root (hidden pool path) round-trips through `reverse`.
    if rem == b"/" { rem = &rem[..0]; }
    let backing = join(&m.root, rem);
    // The hidden superblock space is reachable only through a mount whose
    // root is in it (a bind of `/` must not expose it).
    if is_sb_path(&backing) && !is_sb_path(&m.root) { return None; }
    Some(Xlat { backing, mnt_id: m.id, ns_prefix_len: consumed, flags: m.flags })
}

/// Rewrite namespace path `path` (absolute, normalised) of mount namespace
/// `ns` to its backing path. `None` when the namespace has no tree.
pub fn translate(ns: NsId, path: &[u8]) -> Option<Xlat> {
    let g = NS.lock();
    walk(&g.get(&ns)?.mnts, path)
}

/// Is `path` of the tree `ns` the backing path of the same name, in mount `id` with no other one on the way, and has `id` (all of a
/// volume, mounted on `/`) none of `flags` and no pin? What [`translate`] would say of it, without a copy.
pub fn on_root(ns: NsId, id: u32, path: &[u8], flags: u8) -> bool {
    let g = NS.lock();
    let Some(t) = g.get(&ns).map(|n| &n.mnts[..]) else { return false };
    let Some(m) = root_idx(t).map(|r| &t[top_of(t, r)]) else { return false };
    m.id == id && &*m.root == b"/" && m.pin.is_none() && m.flags & flags == 0
        && path.len() > 1 && !is_sb_path(path) && next_mount(t, id, path).is_none()
}

/// True when namespace path `ns_path` (normalised, absolute) is exactly the
/// mountpoint of a non-root mount (Linux: rename/unlink/rmdir give EBUSY).
pub fn is_mount_root(ns: NsId, ns_path: &[u8]) -> bool {
    ns_path.len() > 1 && translate(ns, ns_path).map_or(false, |x| x.ns_prefix_len == ns_path.len())
}

/// mntiso-bindpin (D5): bumped by every name-changing op (rename, unlink,
/// rmdir, symlink); a pinned mount re-verifies its root only when this moved.
pub static NAME_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
pub fn name_gen_bump() { NAME_GEN.fetch_add(1, Ordering::SeqCst); }
pub fn name_gen() -> u64 { NAME_GEN.load(Ordering::SeqCst) }

/// `(backing root, pin, verified gen)` of mount `id` when it is pinned.
pub fn pin_of(ns: NsId, id: u32) -> Option<(Vec<u8>, (u64, u64), u64)> {
    let g = NS.lock();
    let m = g.get(&ns)?.mnts.iter().find(|m| m.id == id)?;
    m.pin.map(|p| (m.root.to_vec(), p, m.vgen))
}
/// Set the pin of mount `id` (bind time) and mark it verified at `gen`.
pub fn pin_set(ns: NsId, id: u32, pin: (u64, u64), gen: u64) {
    if let Some(m) = NS.edit_pins().get_mut(&ns).and_then(|n| n.mnts.iter_mut().find(|m| m.id == id)) { m.pin = Some(pin); m.vgen = gen; }
}
/// Record a successful verification at `gen` (never moves it backwards).
pub fn pin_verified(ns: NsId, id: u32, gen: u64) {
    if let Some(m) = NS.edit_pins().get_mut(&ns).and_then(|n| n.mnts.iter_mut().find(|m| m.id == id)) { if m.vgen < gen { m.vgen = gen; } }
}
/// bindpin: hidden backing names that keep the inode of an unlinked file bind
/// source alive (Linux keeps the dentry pinned). Registered by `unlink`,
/// released by `orphan_take_unused` once no mount in any namespace has them as root.
/// (path, failed delete attempts so far)
/// Lock order: ORPHANS before NS.
/// By a number that does not change, so that a rename changes the path where it is and needs no memory for that.
static ORPHANS: Mutex<BTreeMap<u64, (Vec<u8>, u8)>> = Mutex::new(BTreeMap::new());
fn orphan_put(path: Vec<u8>, tries: u8) {
    static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    ORPHANS.lock().insert(NEXT.fetch_add(1, Ordering::Relaxed), (path, tries));
}
static ORPHAN_SEQ: AtomicU32 = AtomicU32::new(1);
/// Self-test counters: full mount-root scans done by `orphan_take_unused`, next name number.
static ORPHAN_SCANS: AtomicU32 = AtomicU32::new(0);
pub fn orphan_stats() -> (u32, u32, usize) { (ORPHAN_SCANS.load(Ordering::Relaxed), ORPHAN_SEQ.load(Ordering::Relaxed), ORPHANS.lock().len()) }
/// Set the first time an orphan is queued, never cleared: while false, `orphans_any()` is false without the lock.
static ORPHAN_EVER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn orphan_ever() -> bool { ORPHAN_EVER.load(Ordering::Acquire) }
static ORPHAN_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// True when some mount of any namespace has backing root `path`. Only a
/// file (or link) bind can match a path being unlinked.
pub fn root_in_use(path: &[u8]) -> bool {
    NS.lock().values().any(|n| n.mnts.iter().any(|m| &*m.root == path))
}
/// Hidden sibling name of `path` (same directory, hence the same fs) with a
/// fresh number. The caller renames with RENAME_NOREPLACE and takes the next
/// one on EEXIST: the counter restarts every boot, names may already exist.
pub fn orphan_name_for(path: &[u8]) -> Vec<u8> {
    let i = path.iter().rposition(|&b| b == b'/').unwrap_or(0);
    let mut v = path[..i].to_vec();
    let n = ORPHAN_SEQ.fetch_add(1, Ordering::Relaxed);
    v.extend_from_slice(b"/.leandros-orphan-");
    let mut digits = Vec::new();
    let mut x = n; while x > 0 { digits.push(b'0' + (x % 10) as u8); x /= 10; }
    digits.reverse();
    v.extend_from_slice(&digits);
    v
}
/// Point every mount rooted at `old` at `new` (the renamed inode) and remember `new`.
pub fn orphan_adopt(old: &[u8], new: &[u8]) {
    for n in NS.edit().values_mut() {
        for m in n.mnts.iter_mut() { if &*m.root == old { m.root = new.to_vec().into_boxed_slice(); } }
    }
    ORPHAN_EVER.store(true, Ordering::Release);
    orphan_put(new.to_vec(), 0); // bounded: PATH_MAX
}
pub fn is_orphan(path: &[u8]) -> bool { ORPHANS.lock().values().any(|o| o.0 == path) }
pub fn orphans_any() -> bool { !ORPHANS.lock().is_empty() }
/// A scan of the orphans is pending (read only, `orphan_take_unused` clears it).
#[inline]
pub fn orphan_dirty() -> bool { ORPHAN_DIRTY.load(Ordering::Relaxed) }
/// A mount went away: an orphan may be unreferenced now.
pub fn orphan_mark_dirty() { if orphans_any() { ORPHAN_DIRTY.store(true, Ordering::Release); } }
/// Orphans no mount refers to any more (removed from the registry), a few per call; `[]`
/// unless a mount went away since the last call.
pub fn orphan_take_unused() -> Vec<(Vec<u8>, u8)> {
    if !ORPHAN_DIRTY.swap(false, Ordering::AcqRel) { return Vec::new(); }
    ORPHAN_SCANS.fetch_add(1, Ordering::Relaxed);
    const BATCH: usize = 64;
    let mut dead = Vec::with_capacity(BATCH);
    let mut o = ORPHANS.lock();
    let g = NS.lock();
    let used = |p: &[u8]| g.values().any(|n| n.mnts.iter().any(|m| &*m.root == p));
    o.retain(|_, (p, tries)| {
        if dead.len() == BATCH || used(p) { return true; }
        dead.push((p.clone(), *tries));
        false
    });
    // The rest at the next operation.
    if dead.len() == BATCH { ORPHAN_DIRTY.store(true, Ordering::Release); }
    dead
}
/// Give an orphan back after a failed delete: retried at the next VFS op, at
/// most `ORPHAN_TRIES` attempts in all, then it is dropped (left on disk).
pub const ORPHAN_TRIES: u8 = 3;
pub fn orphan_requeue(p: Vec<u8>, tries: u8) { ORPHAN_EVER.store(true, Ordering::Release); orphan_put(p, tries); ORPHAN_DIRTY.store(true, Ordering::Release); }

/// Backing root of mount `id` (for pinning at bind time).
pub fn root_of(ns: NsId, id: u32) -> Option<Vec<u8>> {
    if let Some(m) = NS.lock().get(&ns).and_then(|n| n.mnts.iter().find(|m| m.id == id)) { return Some(m.root.to_vec()); }
    GONE.lock().iter().find(|e| e.id == id).map(|e| e.root.to_vec())
}

/// What a mount that is gone leaves for the descriptors opened through it: its flags, its backing root, and the backing paths that its
/// locked child mounts covered. As on Linux those stay attached to it, while the other children went with it.
struct Gone { id: u32, flags: u8, root: Box<[u8]>, covers: Covers }
/// Backing paths where other mounts begin. (A `Vec` in it: an `Arc` of a slice cannot say that there is no memory.)
pub type Covers = Arc<Vec<Box<[u8]>>>;
static GONE: Mutex<Pages<Gone>> = Mutex::new(Pages::new());
/// Length of `GONE` at which the entries that no open file refers to are dropped.
static GONE_SWEEP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(GONE_MIN);
const GONE_MIN: usize = 512;

/// The backing paths in mount `m` of `t` that a child mount covers.
fn covers_in(t: &[Mnt], m: &Mnt, locked: bool) -> Result<Covers, i32> {
    covers_of(m, t.iter().filter(|c| c.parent == m.id && (!locked || c.locked & LOCK_MNT != 0)))
}
/// Those that the mounts `on` of `m` cover.
fn covers_of<'a>(m: &Mnt, on: impl Iterator<Item = &'a Mnt>) -> Result<Covers, i32> {
    let mut v = Vec::new();
    for c in on { push(&mut v, if moves::is_out(&c.mp) { boxed(&c.mp[1..])? } else { try_join(&m.root, &c.mp)? })?; }
    fscore::room::arc(v)
}
/// `on`: the locked mounts on `m`.
fn gone_of<'a>(m: &Mnt, on: impl Iterator<Item = &'a Mnt>) -> Result<Gone, i32> {
    Ok(Gone { id: m.id, flags: m.flags, root: boxed(&m.root)?, covers: covers_of(m, on)? })
}
/// What the mounts of `t` leave that go (`goes`: by their place in it).
fn gone_in(t: &[Mnt], goes: impl Fn(usize) -> bool) -> Result<Pages<Gone>, i32> {
    // (id of a mount, place of a locked one on it)
    let mut on: Vec<(u32, u32)> = Vec::new();
    for (i, c) in t.iter().enumerate().filter(|(_, c)| c.locked & LOCK_MNT != 0) { push(&mut on, (c.parent, i as u32))?; }
    on.sort_unstable();
    let mut out = Pages::new();
    if !out.reserve((0..t.len()).filter(|&i| goes(i)).count()) { return Err(-12); }
    for (_, m) in t.iter().enumerate().filter(|x| goes(x.0)) {
        let on = on[on.partition_point(|o| o.0 < m.id)..].iter().take_while(|o| o.0 == m.id);
        out.append([gone_of(m, on.map(|o| &t[o.1 as usize]))?]);
    }
    Ok(out)
}

/// Make room for `n` more in `GONE`; the entries that no open file refers to go when there are many. False: no memory.
fn gone_room(n: usize) -> bool {
    let mut old: Vec<Gone> = Vec::new();
    let len = GONE.lock().len();
    if len + n > GONE_SWEEP.load(Ordering::Relaxed) && old.try_reserve_exact(len).is_ok() {
        let used = crate::ofd::MountsUsed::find();
        // Without an answer, not again with every unmount from now on.
        if used.is_none() { GONE_SWEEP.store(len + n + GONE_MIN, Ordering::Relaxed); }
        if let Some(used) = used {
            let mut g = GONE.lock();
            used.with(|open| g.sweep(&mut old, |e| open(e.id)));
            GONE_SWEEP.store((2 * (g.len() + n)).max(GONE_MIN), Ordering::Relaxed);
        }
    }
    let r = GONE.lock().reserve(n);
    drop(old);
    r
}

/// How many mounts that are gone open files still refer to. None: no memory to find out.
pub fn gone_used() -> Option<usize> {
    let used = crate::ofd::MountsUsed::find()?;
    let g = GONE.lock();
    let mut n = 0;
    used.with(|open| n = g.iter().filter(|e| open(e.id)).count());
    Some(n)
}

/// With the lock of the tree held, before the mounts go: whoever looks for one finds it here or there ([`flags_left`]).
/// Without room nothing is noted, and nothing opens below such a descriptor ([`bounds`]).
fn note_gone(new: Pages<Gone>) -> bool {
    let mut g = GONE.lock();
    let r = g.reserve(new.len());
    if r { g.append(new); }
    r
}

/// For a walk below a descriptor of the mount (`ns`, `id`) that does not go through a mount tree: the backing root of the
/// mount, and the backing paths where another mount begins. The root is None for a mount of namespace 0. ENOENT: nothing is
/// known of the mount any more.
pub fn bounds(rec: Option<(u16, u32)>) -> Result<(Option<Vec<u8>>, Covers), i32> {
    let (ns, id) = match rec { Some(r) if r.0 != u16::MAX => r, r => return Ok((None, ns0::covers(r.map(|r| r.1)))) };
    if let Some(n) = NS.lock().get(&ns) {
        if let Some(m) = n.mnts.iter().find(|m| m.id == id) {
            return Ok((Some(copied(&m.root)?), covers_in(&n.mnts, m, sched::ns::is_dying(ns))?));
        }
    }
    let g = GONE.lock();
    let e = g.iter().find(|e| e.id == id).ok_or(-2)?;
    Ok((Some(copied(&e.root)?), e.covers.clone()))
}

/// The path of the file `backing` in the tree of `ns`, through its mount `id`. None also when the namespace is gone, whose
/// tree stays until the next one is made.
pub fn name_in(ns: NsId, id: u32, backing: &[u8]) -> Option<Vec<u8>> {
    if sched::ns::is_dying(ns) || flags_opt(ns, id).is_none() { return None; }
    reverse(ns, backing, id)
}

/// Flags of mount `id` in `ns`, None when that mount no longer exists.
pub fn flags_opt(ns: NsId, id: u32) -> Option<u8> {
    NS.lock().get(&ns).and_then(|n| n.mnts.iter().find(|m| m.id == id)).map(|m| m.flags)
}

/// [`flags_opt`], or the flags a mount had when it went away. None: nothing is left of it.
pub fn flags_left(ns: NsId, id: u32) -> Option<u8> {
    flags_opt(ns, id).or_else(|| GONE.lock().iter().find(|e| e.id == id).map(|e| e.flags))
}

/// Flags of mount `id` in namespace `ns`, or those it had when it went away while the caller was at a path on it (0 when unknown).
pub fn flags_of(ns: NsId, id: u32) -> u8 { flags_left(ns, id).unwrap_or(0) }

/// Mount point of mount `id` in `ns` when it is a bound nsfs file (a
/// descriptor opened on one is an anon_inode with no backing path of its own,
/// so mount_setattr/move_mount through it name the mount this way).
pub fn nsfs_mountpoint(ns: NsId, id: u32) -> Option<Vec<u8>> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let i = t.iter().position(|m| m.id == id && m.fstype == "nsfs")?;
    Some(ns_mountpoint(t, i))
}

/// Absolute namespace path of the mountpoint of `m`.
fn ns_mountpoint(t: &[Mnt], mut i: usize) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for _ in 0..256 {
        let m = &t[i];
        if m.parent == 0 { break; }
        if &*m.mp != b"/" { parts.push(&m.mp); }
        match t.iter().position(|x| x.id == m.parent) { Some(p) => i = p, None => break }
    }
    let mut v = Vec::new();
    for p in parts.iter().rev() { v.extend_from_slice(p); }
    if v.is_empty() { v.push(b'/'); }
    v
}

/// /dev/random and /dev/urandom are one device here (the VFS names an open
/// descriptor of either `/dev/urandom`).
fn same_dev_name(a: &[u8], b: &[u8]) -> bool {
    let r = |x: &[u8]| x == b"/dev/random" || x == b"/dev/urandom";
    r(a) && r(b)
}

/// The inverse of [`translate`]: the namespace path at which backing path
/// `backing` is visible. Prefers the mount `hint` (the open file's mount id),
/// else the longest covering mount root whose path round-trips.
/// None too when a tree of more than 8192 mounts (copied from the initial namespace) cannot be sorted for want of memory.
pub fn reverse(ns: NsId, backing: &[u8], hint: u32) -> Option<Vec<u8>> {
    let backing = &*crate::own_path(backing);
    let (g, mut order) = lock_order(ns)?;
    let t = &g.get(&ns)?.mnts;
    // The mount the file was opened through names it when its own mountpoint
    // resolves to the same object: a device file bound over another keeps the
    // source's canonical backing path (/dev/random -> /dev/urandom), which
    // would otherwise round-trip to the first mount of that file.
    if hint != 0 {
        if let Some(i) = (0..t.len()).find(|&i| t[i].id == hint) {
            let mp = ns_mountpoint(t, i);
            if mp.len() > 1 { if let Some(x) = walk(t, &mp) { if x.backing == backing || (x.mnt_id == hint && same_dev_name(&x.backing, backing)) { return Some(mp); } } }
        }
    }
    // An object covered by a later mount (a file bound over another file bound
    // onto it) keeps its mountpoint name when named through the hint mount.
    if hint != 0 {
        if let Some(i) = (0..t.len()).find(|&i| t[i].id == hint) {
            let m = &t[i];
            if under(backing, &m.root) {
                let mp = ns_mountpoint(t, i);
                let rest: &[u8] = if &*m.root == b"/" { backing } else { &backing[m.root.len()..] };
                let cand = join(&mp, rest);
                if let Some(x) = walk(t, &cand) { if x.ns_prefix_len == cand.len() && cand.len() > 1 { return Some(cand); } }
            }
        }
    }
    order.extend(0..t.len() as u32);
    order.sort_unstable_by_key(|&i| (t[i as usize].id != hint, core::cmp::Reverse(t[i as usize].root.len()), i));
    for i in order {
        let i = i as usize;
        let m = &t[i];
        if !under(backing, &m.root) { continue; }
        let mp = ns_mountpoint(t, i);
        let rest: &[u8] = if &*m.root == b"/" { backing } else { &backing[m.root.len()..] };
        let cand = join(&mp, rest);
        if let Some(x) = walk(t, &cand) { if x.backing == backing { return Some(cand); } }
    }
    None
}

/// Like [`reverse`] but considers only the mount `hint` (the mount an open
/// descriptor was opened through). A backing path visible under several mounts
/// (bwrap's /newroot and /oldroot are the same tree) is named by that one.
/// An object covered by a later mount on it keeps its mountpoint name.
pub fn reverse_via(ns: NsId, backing: &[u8], hint: u32) -> Option<Vec<u8>> {
    let backing = &*crate::own_path(backing);
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let i = (0..t.len()).find(|&i| t[i].id == hint)?;
    let m = &t[i];
    if !under(backing, &m.root) { return None; }
    let mp = ns_mountpoint(t, i);
    let rest: &[u8] = if &*m.root == b"/" { backing } else { &backing[m.root.len()..] };
    let cand = join(&mp, rest);
    let x = walk(t, &cand)?;
    if x.backing == backing || (x.mnt_id == hint && same_dev_name(&x.backing, backing)) || (x.ns_prefix_len == cand.len() && cand.len() > 1) {
        return Some(cand);
    }
    None
}

/// Like [`reverse`] for a descriptor whose mount is unknown: among the mounts
/// whose path round-trips, the newest wins (a container's rootfs mounts are
/// newer than the copies of the host's, which cover the same backing paths).
pub fn reverse_newest(ns: NsId, backing: &[u8]) -> Option<Vec<u8>> {
    let backing = &*crate::own_path(backing);
    let (g, mut order) = lock_order(ns)?;
    let t = &g.get(&ns)?.mnts;
    order.extend(0..t.len() as u32);
    order.reverse();
    for &i in order.iter() {
        let i = i as usize;
        let m = &t[i];
        if !under(backing, &m.root) { continue; }
        let mp = ns_mountpoint(t, i);
        let rest: &[u8] = if &*m.root == b"/" { backing } else { &backing[m.root.len()..] };
        let cand = join(&mp, rest);
        if let Some(x) = walk(t, &cand) { if x.backing == backing { return Some(cand); } }
    }
    // A descriptor opened before something was mounted on its object (crun
    // opens the target O_PATH, binds onto /proc/self/fd/N, then sets the
    // propagation / attributes through the same descriptor): its backing path
    // names a covered object, so no mount round-trips to it. Linux follows the
    // mount at the end of the magic link; do the same - the name of the
    // mountpoint now resolves to the covering mount.
    for &i in order.iter() {
        let i = i as usize;
        let m = &t[i];
        if !under(backing, &m.root) { continue; }
        let mp = ns_mountpoint(t, i);
        let rest: &[u8] = if &*m.root == b"/" { backing } else { &backing[m.root.len()..] };
        let cand = join(&mp, rest);
        if let Some(x) = walk(t, &cand) { if x.ns_prefix_len == cand.len() && cand.len() > 1 { return Some(cand); } }
    }
    None
}


/// Does the namespace have a tree (i.e. was it created through [`copy`])?
pub fn has_tree(ns: NsId) -> bool { NS.lock().contains_key(&ns) }

/// Install a tree for `dst` as a copy of `src` (0 = synthesized from the
/// ns-0 tables). Mount ids are new; `made` and group/master are copied. When the owner
/// user namespace changes, every mount becomes locked and shared mounts
/// become slaves. Call before the task switches, holding no other locks.
pub fn copy(src: NsId, dst: NsId, dst_owner: NsId, owner_changed: bool) -> Result<(), i32> {
    // Again when a rename moved mounts in between.
    while !copy_once(src, dst, dst_owner, owner_changed, false)? {}
    Ok(())
}
/// `vfs.mnttree=` (0 or off: no, the default): PID 1 gets a mount namespace with a tree of its own, and with it everything it starts.
static FIRST_TREE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub(crate) fn want_first_tree(on: bool) { FIRST_TREE.store(on, Ordering::Relaxed); }
pub fn first_tree_wanted() -> bool { FIRST_TREE.load(Ordering::Relaxed) }
/// The error number (positive) that making it ended with.
static FIRST_TREE_ERR: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);
pub fn first_tree_failed(e: i32) { FIRST_TREE_ERR.store(e.saturating_abs(), Ordering::Relaxed); }
/// `/proc/leandros_mnttree`: whether PID 1 has a tree (`mode`), what the command line asks for, and why there is none all the same (0:
/// no error, init has not changed the root yet or never does).
pub(crate) fn first_tree_text() -> alloc::string::String {
    let word = |on| if on { "on" } else { "off" };
    alloc::format!("mode {}\nwanted {}\nerror {}\n", word(prop::on()), word(first_tree_wanted()), FIRST_TREE_ERR.load(Ordering::Relaxed))
}
/// The tree of that namespace, `dst`: what namespace 0 shows now.
pub fn copy_first(dst: NsId) -> Result<(), i32> {
    while !copy_once(0, dst, 0, false, true)? {}
    Ok(())
}
fn copy_once(src: NsId, dst: NsId, dst_owner: NsId, owner_changed: bool, first: bool) -> Result<bool, i32> {
    let gen = moves::gen(src);
    let (mut mnts, seq) = if src == 0 {
        (crate::ns0_snapshot(first)?, 0)
    } else {
        let mut v = Vec::new();
        loop {
            let g = NS.lock();
            let Some(s) = g.get(&src) else { return Err(-22) };
            if v.capacity() >= s.mnts.len() {
                for m in s.mnts.iter() { v.push(m.try_clone()?); }
                // Under the lock: the last umount in `src` would end a superblock that the copy has.
                for m in v.iter() { sb_get(m.sb); }
                break (v, s.seq);
            }
            let want = s.mnts.len();
            drop(g);
            v = grown(want)?;
        }
    };
    // Nothing can fail from here on. Consecutive new ids, in the order of the table.
    let base = alloc_mnt_ids(mnts.len());
    for i in 0..mnts.len() {
        let parent = mnts[i].parent;
        mnts[i].parent = mnts.iter().position(|m| m.id == parent).map_or(0, |p| base + p as u32);
    }
    for (i, m) in mnts.iter_mut().enumerate() {
        m.id = base + i as u32;
        if src == 0 { sb_get(m.sb); }
        if owner_changed {
            m.locked |= LOCK_MNT | LOCK_ATIME | (m.flags & 0x0f);
            if m.group != 0 { m.master = m.group; m.group = 0; }
        }
    }
    let mut g = NS.edit();
    // (Or when something was mounted on a shared mount, which the copy has to get, too.)
    if moves::gen(src) != gen || (src != 0 && prop::on() && g.get(&src).is_some_and(|s| s.seq != seq)) {
        drop(g);
        for m in mnts.iter() { sb_put(m.sb); }
        return Ok(false);
    }
    moves::also(src, dst);
    g.insert(dst, MntNs { owner_user: dst_owner, mnts, seq });
    Ok(true)
}

// ── Mount, bind and umount inside a namespace (lane M1) ─────────────────────

/// Upper bound on mounts per namespace (Linux `fs.mount-max` is 100000). With `vfs.mnttree=1` the mounts of the whole system are in
/// one tree, so it has room for more. (Not for any number: a walk looks at every mount, under the lock.)
pub fn mnt_max() -> usize { if prop::on() { 4096 } else { 1024 } }

/// Like [`walk`] but returns the final mount's index and how many bytes of
/// `path` the walk consumed up to and including that mount's mountpoint.
fn walk_idx(t: &[Mnt], path: &[u8]) -> Option<(usize, usize)> {
    let mut cur = top_of(t, root_idx(t)?);
    let mut consumed = 0usize;
    for _ in 0..256 {
        let id = t[cur].id;
        let rem = &path[consumed..];
        let best = next_mount(t, id, rem);
        match best {
            Some((i, m)) => { consumed += m.mp.len(); cur = top_of(t, i); }
            None => break,
        }
    }
    Some((cur, consumed))
}

/// Indices of every mount below mount id `id` (transitively).
fn descendants(t: &[Mnt], id: u32) -> Result<Vec<usize>, i32> {
    // (id of a mount, place of one on it)
    let mut on: Vec<(u32, u32)> = Vec::new();
    on.try_reserve_exact(t.len()).map_err(|_| -12)?;
    on.extend(t.iter().enumerate().map(|(i, m)| (m.parent, i as u32)));
    on.sort_unstable();
    let mut out: Vec<usize> = Vec::new();
    let mut frontier: Vec<u32> = Vec::new();
    push(&mut frontier, id)?;
    while let Some(p) = frontier.pop() {
        for o in on[on.partition_point(|o| o.0 < p)..].iter().take_while(|o| o.0 == p) {
            push(&mut out, o.1 as usize)?;
            push(&mut frontier, t[o.1 as usize].id)?;
        }
    }
    Ok(out)
}

/// Where a new mount for `dst` attaches: (parent id, mountpoint relative to it).
fn attach_point(t: &[Mnt], dst: &[u8]) -> Result<(u32, Box<[u8]>), i32> {
    let (di, doff) = walk_idx(t, dst).ok_or(-22)?;
    let rem = &dst[doff..];
    Ok((t[di].id, boxed(if rem.is_empty() { b"/" } else { rem })?))
}

/// `vfs.mnttree=1`: what stays visible when a file system is mounted on `/`, with all below it.
const CARRIED: [&[u8]; 5] = [b"/dev", b"/proc", b"/sys", b"/run", b"/tmp"];
/// The mounts of [`CARRIED`] on the mount `from` are on `to` from now on: how many.
fn carry(t: &mut [Mnt], from: u32, to: u32) -> usize {
    let mut n = 0;
    for m in t.iter_mut().filter(|m| m.parent == from && carried(m)) { m.parent = to; n += 1; }
    n
}
fn carried(m: &Mnt) -> bool { CARRIED.iter().any(|c| under(&m.mp, c)) }
/// `/` of the first tree takes only the file system of a disk or a server.
fn root_refuses(ns: NsId, dst: &[u8]) -> bool { ns != 0 && ns == sched::ns::first_mntns() && dst == b"/" }
/// Does a walk to `path` that used `off` bytes of it end at a mount point? (`/` is that of the topmost root.)
fn at_mount(path: &[u8], off: usize) -> bool { off == path.len() || (path == b"/" && sched::ns::first_mntns() != 0) }

/// Room for `n` new mounts, and the first of their ids. Without locks.
fn new_mounts(n: usize) -> Result<(Vec<Mnt>, u32), i32> { let v = grown(n)?; let c = v.capacity(); Ok((v, alloc_mnt_ids(c))) }

/// `mount --bind` (`rec == false`) or `--rbind` of namespace path `src` onto
/// `dst`, in namespace `ns` only. A non-recursive bind of a tree with locked
/// children is EINVAL (it would expose what the locks cover); an unbindable
/// source is EINVAL. Returns the new top mount id.
pub fn bind(ns: NsId, src: &[u8], dst: &[u8], rec: bool) -> Result<u32, i32> {
    if root_refuses(ns, dst) { return Err(-16); }
    let (mut add, mut n, mut base) = (Vec::new(), 1, 0);
    let mut room = prop::Room::new();
    loop {
        let mut g = lock_tree(ns, n)?;
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        n = clone_subtree(t, src, rec, &mut add, base)?;
        if t.len() + n > mnt_max() { return Err(-28); }
        if n > add.capacity() { drop(g); (add, base) = new_mounts(n)?; continue; }
        if n > t.capacity() - t.len() { continue; }
        let (pid, mp) = attach_point(t, dst)?;
        add[0].parent = pid;
        add[0].mp = mp;
        if prop::on() && !prop::attach(&mut g, ns, &mut add, 0, n, &mut room)? { drop(g); room.grow()?; continue; }
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        for m in add.iter() { sb_get(m.sb); }
        t.append(&mut add);
        set_always_nosuid(t);
        return Ok(t[t.len() - n].id);
    }
}

/// The mount namespace path `src` lies on and the rest of the path below that
/// mount's root, when it may be cloned (all below it as well when `rec`): an
/// unbindable mount, and one with locked children below `src` when they would
/// stay behind, is EINVAL.
fn clone_source<'a>(t: &[Mnt], src: &'a [u8], rec: bool) -> Result<(usize, &'a [u8]), i32> {
    let (si, soff) = walk_idx(t, src).ok_or(-2)?;
    // A source spelled with a trailing slash (`/oldroot/`, bwrap's `--ro-bind / /`)
    // names the mount root itself: the children keep their mountpoints.
    let mut sub: &[u8] = &src[soff..];
    while sub.last() == Some(&b'/') { sub = &sub[..sub.len() - 1]; }
    if t[si].unbindable { return Err(-22); }
    let sid = t[si].id;
    let in_sub = |mp: &[u8]| sub.is_empty() || (mp != b"/" && under(mp, sub));
    if !rec && t.iter().any(|c| c.parent == sid && c.locked & LOCK_MNT != 0 && in_sub(&c.mp)) { return Err(-22); }
    Ok((si, sub))
}

/// Linux `clone_private_mount`, for a stacking file system's layer directory
/// at namespace path `src`: (id and flags of the mount it lies on, its backing
/// path). EINVAL when that mount may not be cloned alone.
pub fn private_clone(ns: NsId, src: &[u8]) -> Result<(u32, u8, Vec<u8>), i32> {
    let g = NS.lock();
    let t = &g.get(&ns).ok_or(-22)?.mnts;
    let (si, sub) = clone_source(t, src, false)?;
    let m = &t[si];
    Ok((m.id, m.flags, try_join(&m.root, sub)?.into_vec()))
}

/// Copy the mount tree rooted at namespace path `src` (all of it when `rec`,
/// only the top mount otherwise) into `out`, as many as it has room for: when the
/// returned number of mounts is larger, enlarge it without the lock and start
/// again. `out` starts with the new top
/// mount, detached (`parent == 0`, `mp == "/"`, not locked), with the ids from `base` on; the caller
/// attaches it and takes the superblock references. A non-recursive copy of a
/// tree with locked children is EINVAL (it would expose what the locks
/// cover); an unbindable source is EINVAL.
fn clone_subtree(t: &[Mnt], src: &[u8], rec: bool, out: &mut Vec<Mnt>, base: u32) -> Result<usize, i32> {
    out.clear();
    let (si, sub) = clone_source(t, src, rec)?;
    let sm = &t[si];
    let sid = sm.id;
    let top_id = base;
    let made = if out.capacity() > 0 { made_now(1) } else { 0 };
    let mut n = 1;
    if out.capacity() > 0 {
        let mut top = sm.try_clone()?;
        (top.id, top.made) = (top_id, made);
        top.parent = 0;
        top.mp = boxed(b"/")?;
        top.root = try_join(&sm.root, sub)?;
        top.locked &= !LOCK_MNT;
        top.over_root = false;
        out.push(top);
    }
    if rec {
        // (old id, new id) of every cloned mount; those from `done` on still have to be looked into.
        let mut map: Vec<(u32, u32)> = Vec::new();
        push(&mut map, (sid, top_id))?;
        let mut done = 0;
        while let Some(&(old, new_parent)) = map.get(done) {
            done += 1;
            for c in t.iter().filter(|c| c.parent == old) {
                // Linux copy_tree: skipping a locked unbindable child would
                // reveal what it covers, so the bind fails with EPERM.
                if c.unbindable {
                    if c.locked & LOCK_MNT != 0 { return Err(-1); }
                    continue;
                }
                if old == sid && !(&*c.mp != b"/" && (sub.is_empty() || under(&c.mp, sub))) { continue; }
                let id = base + n as u32; // only counted when there is no room
                push(&mut map, (c.id, id))?;
                n += 1;
                if out.len() == out.capacity() { continue; }
                let mut m = c.try_clone()?;
                (m.id, m.made) = (id, made);
                m.parent = new_parent;
                if old == sid && !sub.is_empty() {
                    let rest = &c.mp[sub.len()..];
                    m.mp = boxed(if rest.is_empty() { b"/" } else { rest })?;
                }
                out.push(m);
            }
        }
    }
    Ok(n)
}

// ── New mount API: detached trees, move_mount, mount_setattr (lane opentree) ──

/// Anonymous (detached) mount namespaces made by open_tree(OPEN_TREE_CLONE):
/// (namespace id, whether the tree root is a directory). The tree lives in
/// `NS` under that id and is freed with the namespace when its last fd closes.
static ANON: Mutex<Vec<(NsId, bool)>> = Mutex::new(Vec::new());

/// Where a detached tree's descriptor now lives after move_mount attached it:
/// (detached id, namespace, id of its first mount). The descriptor keeps naming the
/// moved mount, so mount_setattr(fd, "", AT_EMPTY_PATH) and mount(2) on
/// /proc/self/fd/N act on it at its new place (crun does both right after
/// moving a cloned file/dir bind into the rootfs). Bounded: oldest dropped.
static ATTACHED: Mutex<Vec<(NsId, NsId, u32)>> = Mutex::new(Vec::new());

pub fn attached_at(anon: NsId) -> Option<(NsId, Vec<u8>)> {
    let (ns, id) = ATTACHED.lock().iter().rev().find(|a| a.0 == anon).map(|a| (a.1, a.2))?;
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    Some((ns, ns_mountpoint(t, t.iter().position(|m| m.id == id)?)))
}

/// Is `ns` a detached tree made by open_tree?
pub fn is_anon(ns: NsId) -> bool { ANON.lock().iter().any(|a| a.0 == ns) }

/// Does the detached tree `ns` have a directory as its root?
pub fn anon_is_dir(ns: NsId) -> bool { ANON.lock().iter().find(|a| a.0 == ns).map_or(true, |a| a.1) }

/// Identity of a detached tree's root: the (superblock, root path) of its
/// first mount, as a stable inode number. Two clones of the same mount root
/// (crun compares the maskdir fd with a fresh clone of the path it was moved
/// onto) report the same value, as the same dentry does on Linux.
pub fn anon_root_ident(ns: NsId) -> Option<u64> {
    let g = NS.lock();
    let m = g.get(&ns)?.mnts.first()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (m.sb as u64);
    for &c in m.root.iter() { h = (h ^ c as u64).wrapping_mul(0x100_0000_01b3); }
    Some((h | 0x4000_0000_0000_0000) & !0x8000_0000_0000_0000)
}

/// open_tree(OPEN_TREE_CLONE): copy the tree at `src` (a path in `ns`) into
/// the fresh namespace `anon`, which becomes the detached tree.
pub fn open_tree_clone(ns: NsId, src: &[u8], rec: bool, anon: NsId, anon_owner: NsId, is_dir: bool) -> Result<(), i32> {
    ATTACHED.lock().retain(|a| a.0 != anon); // namespace ids are recycled
    let (mut add, mut base) = (Vec::new(), 0);
    let mut noted = false;
    // Again when a rename moved mounts before the copy is in the table.
    loop {
        let gen = moves::gen(ns);
        let mut g = NS.edit();
        let t = &g.get(&ns).ok_or(-22)?.mnts;
        if t.len() >= mnt_max() { return Err(-28); }
        let n = clone_subtree(t, src, rec, &mut add, base)?;
        if n > add.capacity() { drop(g); (add, base) = new_mounts(n)?; continue; }
        if !noted { drop(g); lock_room(&ANON, 1)?.push((anon, is_dir)); noted = true; continue; }
        if moves::gen(ns) != gen { continue; }
        for m in add.iter() { sb_get(m.sb); }
        moves::also(ns, anon);
        g.insert(anon, MntNs { owner_user: anon_owner, mnts: add, seq: 0 });
        break;
    }
    Ok(())
}

/// Is the tmpfs mount `t[i]` one that is always nosuid: by its mount point ([`crate::tmpfs_always_nosuid`]), or as (part of) a
/// built-in root?
fn stays_nosuid(t: &[Mnt], i: usize) -> bool {
    t[i].fstype == "tmpfs" && (crate::in_tmpfs_root(&t[i].root) || short_mountpoint(t, i, &mut [0; 272]).is_some_and(crate::tmpfs_always_nosuid))
}
/// [`ns_mountpoint`] without memory of its own, for use under the lock of the mount table, where an allocation cannot wait for memory.
/// None when it does not fit in `buf`. (Room for `/run/user/` and a name of 255 bytes.)
fn short_mountpoint<'a>(t: &[Mnt], mut i: usize, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut at = buf.len();
    for _ in 0..256 {
        let m = &t[i];
        if m.parent == 0 { break; }
        if &*m.mp != b"/" {
            at = at.checked_sub(m.mp.len())?;
            buf[at..at + m.mp.len()].copy_from_slice(&m.mp);
        }
        match t.iter().position(|x| x.id == m.parent) { Some(p) => i = p, None => break }
    }
    if at == buf.len() { at -= 1; buf[at] = b'/'; }
    Some(&buf[at..])
}
/// After mounts of `t` were made or moved: those that are always nosuid are.
fn set_always_nosuid(t: &mut [Mnt]) {
    for i in 0..t.len() { if t[i].flags & MNT_NOSUID == 0 && stays_nosuid(t, i) { t[i].flags |= MNT_NOSUID; } }
}
/// `clr` without the flag that mount `t[i]` always has.
fn may_clear(t: &[Mnt], i: usize, clr: u8) -> u8 { if clr & MNT_NOSUID != 0 && stays_nosuid(t, i) { clr & !MNT_NOSUID } else { clr } }

/// move_mount() of a detached tree: graft it at `dst` in `ns`. The detached
/// tree is consumed (a second attach is EINVAL).
pub fn move_attach(ns: NsId, anon: NsId, dst: &[u8]) -> Result<(), i32> {
    if root_refuses(ns, dst) { return Err(-16); }
    let mut room = prop::Room::new();
    loop {
        let mut g = loop {
            let n = mount_count(anon);
            if n == 0 { return Err(-22); }
            let g = lock_tree(ns, n)?;
            if g.get(&anon).map_or(0, |a| a.mnts.len()) <= n { break g; }
        };
        let mut mnts = match g.get_mut(&anon) { Some(a) => core::mem::take(&mut a.mnts), None => return Err(-22) };
        if mnts.is_empty() { return Err(-22); }
        let mut top = 0;
        let res = (|| -> Result<bool, i32> {
            let (pid, mp) = attach_point(&g.get(&ns).ok_or(-22)?.mnts, dst)?;
            let ri = mnts.iter().position(|m| m.parent == 0).ok_or(-22)?;
            let was = core::mem::replace(&mut mnts[ri].mp, mp);
            mnts[ri].parent = pid;
            top = mnts[ri].id;
            let n = mnts.len();
            let r = if prop::on() { prop::attach(&mut g, ns, &mut mnts, ri, n, &mut room) } else { Ok(true) };
            if r != Ok(true) { (mnts[ri].parent, mnts[ri].mp) = (0, was); return r; }
            let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
            t.append(&mut mnts);
            set_always_nosuid(t);
            Ok(true)
        })();
        if res == Ok(true) {
            moves::also(anon, ns);
            let mut a = ATTACHED.lock();
            if a.len() >= 64 { a.remove(0); }
            a.push((anon, ns, top));
            return Ok(());
        }
        if let Some(a) = g.get_mut(&anon) { a.mnts = mnts; }
        drop(g);
        res?;
        room.grow()?;
    }
}

/// move_mount() of an existing mount: re-parent the mount whose root is
/// namespace path `src` onto `dst`. Locked mounts, the namespace root and a
/// destination inside the moved subtree are refused.
pub fn move_mnt(ns: NsId, src: &[u8], dst: &[u8]) -> Result<(), i32> {
    if root_refuses(ns, dst) { return Err(-16); }
    if prop::on() { return prop::move_mnt(ns, src, dst); }
    let mut g = NS.edit();
    let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
    let (si, soff) = walk_idx(t, src).ok_or(-2)?;
    if soff != src.len() && !(src == b"/" && soff == 0) { return Err(-22); }
    if t[si].parent == 0 || t[si].locked & LOCK_MNT != 0 { return Err(-22); }
    let sid = t[si].id;
    let (di, _) = walk_idx(t, dst).ok_or(-2)?;
    if di == si || descendants(t, sid)?.contains(&di) { return Err(-40); }
    let (pid, mp) = attach_point(t, dst)?;
    t[si].parent = pid;
    t[si].mp = mp;
    set_always_nosuid(t);
    Ok(())
}

/// mount_setattr(): set/clear per-mount flags and/or change propagation of the
/// mount rooted at `path` (and of everything below it when `rec`). Clearing a
/// flag the mount is locked to is EPERM; nothing changes on failure.
pub fn setattr(ns: NsId, path: &[u8], set: u8, clr: u8, prop: usize, rec: bool) -> Result<(), i32> {
    {
        let mut g = NS.edit();
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        let (i, off) = walk_idx(t, path).ok_or(-2)?;
        if off != path.len() && !(path == b"/" && off == 0) { return Err(-22); }
        let mut idx: Vec<usize> = alloc::vec![i];
        if rec { idx = descendants(t, t[i].id)?; push(&mut idx, i)?; }
        if idx.iter().any(|&k| !t[k].may_get((t[k].flags & !may_clear(t, k, clr)) | set)) { return Err(-1); }
        for &k in idx.iter() { t[k].flags = (t[k].flags & !may_clear(t, k, clr)) | set; }
    }
    if prop != 0 {
        let r = set_propagation(ns, path, prop | if rec { MS_REC } else { 0 });
        if r != 0 { return Err(r); }
    }
    Ok(())
}

/// The mounts that [`setattr`] of `at` with MNT_RDONLY in `set` would make read-only and that are not yet: their ids.
pub fn to_rdonly(ns: NsId, at: Result<&[u8], u32>, rec: bool) -> Result<Vec<u32>, i32> {
    let g = NS.lock();
    let Some(t) = g.get(&ns).map(|n| &n.mnts) else { return Ok(Vec::new()) };
    let i = match at {
        Ok(path) => walk_idx(t, path).filter(|&(_, off)| off == path.len() || (path == b"/" && off == 0)).map(|(i, _)| i),
        Err(id) => t.iter().position(|m| m.id == id),
    };
    let Some(i) = i else { return Ok(Vec::new()) };
    let mut ids = Vec::new();
    for k in core::iter::once(i).chain(if rec { descendants(t, t[i].id)? } else { Vec::new() }) { if t[k].flags & MNT_RDONLY == 0 { push(&mut ids, t[k].id)?; } }
    Ok(ids)
}

/// Id of the mount whose mount point is exactly `path` in namespace `ns` (the top of that stack).
pub fn mount_id_at(ns: NsId, path: &[u8]) -> Option<u32> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let (i, off) = walk_idx(t, path)?;
    if off != path.len() && !(path == b"/" && off == 0) { return None; }
    Some(t[i].id)
}

/// `setattr` for the mount with id `id` (an attached fsmount descriptor keeps naming its mount
/// across pivot_root and moves, which a stored path would not).
pub fn setattr_id(ns: NsId, id: u32, set: u8, clr: u8, prop: usize, rec: bool) -> Result<(), i32> {
    let mp = {
        let mut g = NS.edit();
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        let i = t.iter().position(|m| m.id == id).ok_or(-22)?;
        let mut idx: Vec<usize> = alloc::vec![i];
        if rec { idx = descendants(t, id)?; push(&mut idx, i)?; }
        if idx.iter().any(|&k| !t[k].may_get((t[k].flags & !may_clear(t, k, clr)) | set)) { return Err(-1); }
        for &k in idx.iter() { t[k].flags = (t[k].flags & !may_clear(t, k, clr)) | set; }
        ns_mountpoint(t, i)
    };
    if prop != 0 && prop::on() { return prop::set(ns, Err(id), prop & !MS_REC, rec); }
    if prop != 0 {
        let r = set_propagation(ns, &mp, prop | if rec { MS_REC } else { 0 });
        if r != 0 { return Err(r); }
    }
    Ok(())
}

/// fspick: `(fstype, flags)` of the mount whose mount point is exactly `path` in namespace `ns`.
pub fn mount_info_at(ns: NsId, path: &[u8]) -> Option<(&'static str, u8)> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let (i, off) = walk_idx(t, path)?;
    if off != path.len() && !(path == b"/" && off == 0) { return None; }
    Some((t[i].fstype, t[i].flags))
}

/// Namespace references held by `nsfs` superblocks: sb id -> namespace id.
static NSFS_SB: Mutex<Vec<(SbId, u16)>> = Mutex::new(Vec::new());

fn nsfs_destroy(root: &[u8]) {
    let n = root.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    let sbid: SbId = core::str::from_utf8(&root[root.len() - n..]).ok().and_then(|d| d.parse().ok()).unwrap_or(0);
    let id = {
        let mut t = NSFS_SB.lock();
        t.iter().position(|e| e.0 == sbid).map(|i| t.remove(i).1)
    };
    if let Some(id) = id { crate::sched_ns_put(id); }
}

/// A superblock for a bound nsfs file: it OWNS one namespace reference
/// (already taken by the caller, who keeps it on an error) and drops it when the last mount (or mount
/// namespace copy) of the file goes away.
pub fn nsfs_sb_new(id: u16) -> Result<SbId, i32> {
    let (sb, _) = sb_create("nsfs", Some(nsfs_destroy))?;
    match lock_room(&NSFS_SB, 1) {
        Ok(mut t) => { t.push((sb, id)); Ok(sb) }
        Err(e) => { sb_put(sb); Err(e) }
    }
}

/// Bind a namespace file (synthetic source `/.leandros-ns/<kind>/<id>`, one
/// namespace reference already taken for `synth`) onto the file at namespace
/// path `dst` of mount namespace `ns`. On error the reference is dropped.
pub fn bind_nsfs(ns: NsId, synth: &[u8], dst: &[u8]) -> Result<u32, i32> {
    let Some((_, id)) = ns0::ns_src(synth) else { return Err(-22) };
    let sb = match nsfs_sb_new(id) { Ok(sb) => sb, Err(e) => { crate::sched_ns_put(id); return Err(e); } };
    let r = add_mount(ns, dst, synth, sb, "nsfs", b"nsfs", MNT_NOSUID);
    // No mount took the reference: putting an unreferenced sb destroys it.
    if r.is_err() { sb_put(sb); }
    r
}

/// Attach a brand-new mount (a fresh superblock, already referenced by the
/// caller's `sb_create` + this call) at namespace path `dst`.
pub fn add_mount(ns: NsId, dst: &[u8], root: &[u8], sb: SbId, fstype: &'static str, device: &[u8], flags: u8) -> Result<u32, i32> {
    let mut m = mk(alloc_mnt_ids(1), 0, b"/", root, sb)?;
    m.made = made_now(1);
    m.flags = flags;
    m.fstype = fstype;
    m.device = boxed(device)?;
    m.over_root = root_refuses(ns, dst);
    if m.over_root && !sb_on_volume(sb) && !fstype.starts_with("fuse") { return Err(-16); }
    let mut room = prop::Room::new();
    let mut g = loop {
        let mut g = lock_tree(ns, 1)?;
        (m.parent, m.mp) = attach_point(&g.get(&ns).ok_or(-22)?.mnts, dst)?;
        if !prop::on() || prop::attach(&mut g, ns, core::slice::from_mut(&mut m), 0, 1, &mut room)? { break g; }
        drop(g);
        room.grow()?;
    };
    let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
    let (id, below) = (m.id, m.parent);
    sb_get(sb);
    if m.over_root { carry(t, below, id); }
    t.push(m);
    set_always_nosuid(t);
    Ok(id)
}

/// Linux `mnt_already_visible` for proc and sysfs mounts by a task in a
/// non-initial user namespace: some mount of `fstype` exposing the whole
/// filesystem (root = its tree root) is in `ns`, with nothing locked stacked
/// on it and no locked flag the new mount would drop.
pub fn fully_visible(ns: NsId, fstype: &str, new_flags: u8) -> bool {
    let g = NS.lock();
    let Some(n) = g.get(&ns) else { return false };
    let t = &n.mnts;
    let full: &[u8] = if fstype == "proc" { b"/proc" } else { b"/sys" };
    t.iter().any(|m| {
        m.fstype == fstype && &*m.root == full
            && m.may_get(new_flags)
            && !t.iter().any(|c| c.parent == m.id && c.locked & LOCK_MNT != 0)
    })
}

/// The id of the mount at exactly `target` in namespace `ns`, as open files record it. None for a mount [`umount`] refuses with
/// EINVAL anyway.
pub fn umountable_at(ns: NsId, target: &[u8]) -> Option<u32> {
    let g = NS.lock();
    let n = g.get(&ns)?;
    match walk_idx(&n.mnts, target) { Some((i, off)) if at_mount(target, off) && n.mnts[i].parent != 0 && n.mnts[i].locked & LOCK_MNT == 0 => Some(n.mnts[i].id), _ => None }
}

/// Is there a mount at exactly `target` that [`umount`] would take away, were it not busy?
pub fn may_umount(ns: NsId, target: &[u8]) -> bool {
    let g = NS.lock();
    let Some(t) = g.get(&ns).map(|n| &n.mnts) else { return false };
    let Some((i, off)) = walk_idx(t, target) else { return false };
    (off == target.len() || (target == b"/" && off == 0)) && t[i].parent != 0 && t[i].locked & LOCK_MNT == 0
}

/// umount2 of the mount at namespace path `target`. With `id` only while that is the mount there ([`umountable_at`]; 0: none):
/// [`UMOUNT_OTHER`] when another one is, whose users the caller has not asked for. The mount must be the
/// final component's mountpoint (EINVAL otherwise), not the namespace root,
/// not locked (EINVAL), and without submounts unless `detach` (EBUSY). A
/// detach takes every descendant, locked or not, with it.
/// See [`umount`].
pub const UMOUNT_OTHER: i32 = -11;
/// The superblock of the mount at `target` in namespace `ns` when every reference of that superblock is a
/// mount of this namespace (no other namespace copy, no other holder): `(sb, mounts of it in `ns`)`.
pub fn sole_sb_at(ns: NsId, target: &[u8]) -> Option<(SbId, usize)> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let (i, off) = walk_idx(t, target)?;
    if !at_mount(target, off) { return None; }
    let sb = t[i].sb;
    let local = t.iter().filter(|x| x.sb == sb).count();
    if sb == 0 || sb_refs(sb)? as usize > local { return None; }
    Some((sb, local))
}

/// Remove mount `id` and all below it from `t`: their superblocks. `note` gets what they leave; when it has no room, or without
/// memory, nothing is changed.
fn take_tree(t: &mut Vec<Mnt>, id: u32, note: impl FnOnce(Pages<Gone>) -> bool) -> Result<Vec<SbId>, i32> {
    let mut go = descendants(t, id)?;
    if let Some(i) = t.iter().position(|m| m.id == id) { push(&mut go, i)?; }
    go.sort_unstable();
    let mut sbs = Vec::new();
    for &i in &go { push(&mut sbs, t[i].sb)?; }
    if !note(gone_in(t, |i| go.binary_search(&i).is_ok())?) { return Err(-12); }
    let mut i = 0;
    t.retain(|_| { i += 1; go.binary_search(&(i - 1)).is_err() });
    Ok(sbs)
}

pub fn umount(ns: NsId, target: &[u8], detach: bool, id: Option<u32>) -> Result<(), i32> {
    // (The sweep is not for under the lock; few go at a time.)
    if !gone_room(16) { return Err(-12); }
    let _run = sched::ksync::must_finish(); // the mounts are gone before their superblocks are
    let dead_sbs: Vec<SbId> = {
        let mut g = NS.edit();
        let t = &mut g.get_mut(&ns).ok_or(-22)?.mnts;
        let (i, off) = walk_idx(t, target).ok_or(-22)?;
        // `/` names the top of the root's overmount stack (offset 0).
        if off != target.len() && !(target == b"/" && off == 0) { return Err(-22); }
        let m = &t[i];
        if m.parent == 0 { return Err(-22); }
        if m.locked & LOCK_MNT != 0 { return Err(-22); }
        if id.is_some_and(|id| id != m.id) && off == target.len() { return Err(UMOUNT_OTHER); }
        let id = m.id;
        if !detach && t.iter().any(|c| c.parent == id) { return Err(-16); }
        take_tree(t, id, note_gone)?
    };
    for sb in dead_sbs { sb_put(sb); }
    orphan_mark_dirty();
    Ok(())
}

/// Result of a tree pivot: how stored namespace paths move.
pub struct PivotMap {
    /// Namespace path of the new root before the pivot.
    pub new_root: Vec<u8>,
    /// Namespace path (in the new tree) at which the old root now sits.
    pub old_at: Vec<u8>,
}

impl PivotMap {
    /// Where the namespace path `p` (absolute, normalised) lives after the
    /// pivot. A path under the new root loses that prefix; the rest of the
    /// old tree is reached through the old root's new attachment point. The
    /// old root itself (`/`) is the new root for the tasks standing on it.
    pub fn map(&self, p: &[u8]) -> Vec<u8> {
        if p == b"/" { return b"/".to_vec(); }
        if under(p, &self.new_root) {
            let rest = &p[self.new_root.len()..];
            return if rest.is_empty() { b"/".to_vec() } else { rest.to_vec() };
        }
        if &*self.old_at == b"/" { return p.to_vec(); }
        let mut v = self.old_at.clone();
        v.extend_from_slice(p);
        v
    }
}

fn is_shared(m: &Mnt) -> bool { m.group != 0 }

/// pivot_root(2) in mount namespace `ns` (not the initial one). The mount at
/// `new_path` becomes the root mount and the old root mount is attached at
/// `put_old`; `MNT_LOCKED` moves from the old root to the new one. When the
/// old root was mounted on `/`, the new one takes its place there and what is
/// below stays covered, as on Linux (`root_parent`). Errors
/// follow Linux: EINVAL (not a mountpoint, put_old not under new_root, a
/// shared parent, new root locked), EBUSY (new_root or put_old on the current
/// root mount).
pub fn pivot_root(ns: NsId, new_path: &[u8], put_old: &[u8]) -> Result<PivotMap, i32> {
    let mut g = NS.edit();
    pivot(&mut g.get_mut(&ns).ok_or(-22)?.mnts, new_path, put_old)
}
fn pivot(t: &mut [Mnt], new_path: &[u8], put_old: &[u8]) -> Result<PivotMap, i32> {
    let (ri, _) = walk_idx(t, b"/").ok_or(-22)?;
    let (ni, noff) = walk_idx(t, new_path).ok_or(-22)?;
    if noff != new_path.len() && !(new_path == b"/" && noff == 0) { return Err(-22); }
    let (yi, yoff) = walk_idx(t, put_old).ok_or(-22)?;
    if ni == ri || yi == ri {
        // The root mount: new_root on it is EBUSY; a put_old on it is either
        // EBUSY or, outside the new root, EINVAL.
        if ni == ri { return Err(-16); }
    }
    let xi = t.iter().position(|m| m.id == t[ni].parent).ok_or(-22)?;
    if is_shared(&t[yi]) || is_shared(&t[xi]) { return Err(-22); }
    let under_root = t[ri].parent;
    if under_root != 0 && t.iter().any(|m| m.id == under_root && is_shared(m)) { return Err(-22); }
    if t[ni].locked & LOCK_MNT != 0 { return Err(-22); }
    // put_old must lie inside the new root's tree.
    let mut cur = yi;
    let mut inside = false;
    for _ in 0..256 {
        if cur == ni { inside = true; break; }
        match t.iter().position(|m| m.id == t[cur].parent) { Some(p) => cur = p, None => break }
    }
    if !inside { return Err(-22); }
    if yi == ri { return Err(-16); }
    let rel: Vec<u8> = if yoff >= put_old.len() { b"/".to_vec() } else { put_old[yoff..].to_vec() };
    let new_root: Vec<u8> = if new_path.is_empty() { b"/".to_vec() } else { new_path.to_vec() };
    let old_at: Vec<u8> = if put_old.len() <= new_root.len() || put_old == &new_root[..] { b"/".to_vec() }
        else if new_root == b"/" { put_old.to_vec() } else { put_old[new_root.len()..].to_vec() };
    let yid = t[yi].id;
    // Re-parent: the old root hangs off put_old, the new root becomes the root. (No longer on `/`, the old root keeps what is on it.)
    t[ri].parent = yid;
    t[ri].mp = rel.into_boxed_slice();
    t[ri].over_root = false;
    t[ni].parent = under_root;
    t[ni].mp = b"/".to_vec().into_boxed_slice();
    if t[ri].locked & LOCK_MNT != 0 { t[ri].locked &= !LOCK_MNT; t[ni].locked |= LOCK_MNT; }
    set_always_nosuid(t);
    Ok(PivotMap { new_root, old_at })
}

/// Owner user namespace of `ns`'s mount tree.
pub fn owner_of(ns: NsId) -> Option<NsId> { NS.lock().get(&ns).map(|n| n.owner_user) }

/// Number of mounts in `ns` (tests).
pub fn mount_count(ns: NsId) -> usize { NS.lock().get(&ns).map_or(0, |n| n.mnts.len()) }

/// Free the tree of `ns`, dropping its superblock references.
pub fn release(ns: NsId) {
    ANON.lock().retain(|a| a.0 != ns);
    let n = mount_count(ns);
    gone_room(n);
    let t = {
        let mut g = NS.edit();
        if let Some(gone) = g.get(&ns).and_then(|t| gone_in(&t.mnts, |_| true).ok()) { note_gone(gone); }
        let t = g.remove(&ns);
        if let Some(t) = t.as_ref().filter(|_| prop::on()) { prop::ended(&mut g, &t.mnts); }
        t
    };
    if let Some(t) = t {
        let mut apart: Vec<SbId> = Vec::new();
        for m in t.mnts.iter() {
            if sched::ns::first_mntns() != 0 && sb_on_volume(m.sb) && push(&mut apart, m.sb).is_ok() { continue; }
            sb_put(m.sb);
        }
        if !apart.is_empty() {
            let r = match END_APART.get() { Some(f) => f(apart), None => Err(apart) };
            if let Err(v) = r { for sb in v { sb_put(sb); } }
        }
    }
    orphan_mark_dirty();
}
/// Gives back superblocks of volumes in a thread of its own; Err when there is none. Set by the kernel.
pub static END_APART: spin::Once<fn(Vec<SbId>) -> Result<(), Vec<SbId>>> = spin::Once::new();
/// Is the superblock the one of a disk or of a server's file system, whose end may take long?
fn sb_on_volume(id: SbId) -> bool {
    id != 0 && SB.lock().iter().any(|e| e.id == id && !matches!(e.kind, "tmpfs" | "devpts" | "mqueue" | "cgroup2" | "nsfs" | "overlay" | "fuse"))
}

/// Free the trees of namespaces that died under the scheduler lock, then
/// make their ids reusable. To the end also when the process is killed meanwhile: `ns::reap` has taken them all off its list, so
/// nobody would find them again. No wait in there outlasts a kill (see `sb_put`'s users).
pub fn reap() {
    if !sched::ns::has_zombies() { return; }
    let _run = sched::ksync::must_finish();
    sched::ns::reap(|id| release(id));
}

/// Run `f` on `ns`'s table (leaf lock held: no sched or port calls inside).
pub fn with_ns<R>(ns: NsId, f: impl FnOnce(&mut MntNs) -> R) -> Option<R> {
    NS.edit().get_mut(&ns).map(f)
}

// ── Propagation state and mountinfo rendering (M3) ───────────────────────────

pub const MS_UNBINDABLE: usize = 1 << 17;
pub const MS_PRIVATE: usize = 1 << 18;
pub const MS_SLAVE: usize = 1 << 19;
pub const MS_SHARED: usize = 1 << 20;
pub const MS_REC: usize = 0x4000;

/// Peer-group id the initial namespace's `/` starts in (`shared:1`).
pub const ROOT_GROUP: u32 = 1;
static NEXT_GROUP: AtomicU32 = AtomicU32::new(2);

/// (group, master, unbindable) of one propagation state.
pub type Prop = (u32, u32, bool);

/// Propagation state of namespace-0 mounts, keyed by namespace mountpoint.
/// A mount without an entry is private, except `/` which starts shared. Sorted by the path.
static PROP0: Mutex<Vec<(Vec<u8>, Prop)>> = Mutex::new(Vec::new());
fn prop_at(t: &[(Vec<u8>, Prop)], path: &[u8]) -> Result<usize, usize> { t.binary_search_by(|e| e.0[..].cmp(path)) }

pub fn ns0_prop(path: &[u8]) -> Prop {
    let t = PROP0.lock();
    match prop_at(&t, path).ok().map(|i| t[i].1) {
        Some(p) => p,
        None if path == b"/" => (ROOT_GROUP, 0, false),
        None => (0, 0, false),
    }
}

fn apply_mode(p: Prop, mode: usize) -> Prop {
    match mode {
        MS_SHARED => (if p.0 != 0 { p.0 } else { NEXT_GROUP.fetch_add(1, Ordering::Relaxed) }, p.1, false),
        MS_SLAVE => (0, if p.0 != 0 { p.0 } else { p.1 }, false),
        MS_UNBINDABLE => (0, 0, true),
        _ => (0, 0, false),
    }
}

/// mount(2) MS_SHARED/PRIVATE/SLAVE/UNBINDABLE (+MS_REC) on `path`, a
/// namespace path in `ns`. EINVAL when it is not a mount point or `flags`
/// names several propagation types.
pub fn set_propagation(ns: NsId, path: &[u8], flags: usize) -> i32 {
    let mode = flags & (MS_UNBINDABLE | MS_PRIVATE | MS_SLAVE | MS_SHARED);
    if mode.count_ones() != 1 { return -22; }
    let rec = flags & MS_REC != 0;
    let hit = |p: &[u8]| p == path || (rec && under(p, path));
    if ns == 0 || !has_tree(ns) {
        let mps = match crate::ns0_mountpoints() { Ok(v) => v, Err(e) => return e };
        if !mps.iter().any(|m| m.as_slice() == path) { return -22; }
        let mps: Vec<Vec<u8>> = mps.into_iter().filter(|m| hit(m)).collect();
        let mut g = match lock_room(&PROP0, mps.len()) { Ok(g) => g, Err(e) => return e };
        for m in mps {
            let at = prop_at(&g, &m);
            let cur = at.ok().map(|i| g[i].1).unwrap_or(if m.as_slice() == b"/" { (ROOT_GROUP, 0, false) } else { (0, 0, false) });
            let mut n = apply_mode(cur, mode);
            // `/` is the one peer group of ns 0 at id 1: re-sharing it returns there.
            if m.as_slice() == b"/" && mode == MS_SHARED && cur.0 == 0 { n.0 = ROOT_GROUP; }
            match at { Ok(i) => g[i].1 = n, Err(i) => g.insert(i, (m, n)) }
        }
        return 0;
    }
    if prop::on() { return prop::set(ns, Ok(path), mode, rec).err().unwrap_or(0); }
    with_ns(ns, |n| {
        if !(0..n.mnts.len()).any(|i| ns_mountpoint(&n.mnts, i) == path) { return -22; }
        for i in 0..n.mnts.len() {
            if !hit(&ns_mountpoint(&n.mnts, i)) { continue; }
            let m = &mut n.mnts[i];
            let r = apply_mode((m.group, m.master, m.unbindable), mode);
            m.group = r.0; m.master = r.1; m.unbindable = r.2;
        }
        0
    }).unwrap_or(-22)
}

fn push_u32(v: &mut Text, mut n: u32) {
    let mut d = [0u8; 10]; let mut i = d.len();
    loop { i -= 1; d[i] = b'0' + (n % 10) as u8; n /= 10; if n == 0 { break; } }
    v.extend_from_slice(&d[i..]);
}

/// Per-mount option list: `rw|ro` then the nosuid/nodev/... flags.
fn push_flag_opts(v: &mut Text, flags: u8) {
    v.extend_from_slice(if flags & MNT_RDONLY != 0 { b"ro" } else { b"rw" });
    for (bit, name) in [(MNT_NOSUID, &b",nosuid"[..]), (MNT_NODEV, b",nodev"), (MNT_NOEXEC, b",noexec"),
                        (MNT_NOATIME, b",noatime"), (MNT_NODIRATIME, b",nodiratime")] {
        if flags & bit != 0 { v.extend_from_slice(name); }
    }
    if flags & MNT_STRICTATIME == 0 && flags & MNT_NOATIME == 0 { v.extend_from_slice(b",relatime"); }
    if flags & MNT_NOSYMFOLLOW != 0 { v.extend_from_slice(b",nosymfollow"); }
}

/// Linux escapes space, tab, newline and backslash as octal in path fields.
pub(crate) fn push_esc(v: &mut Text, s: &[u8]) {
    for &c in s {
        if matches!(c, b' ' | b'\t' | b'\n' | b'\\') {
            v.extend_from_slice(&[b'\\', b'0' + (c >> 6), b'0' + ((c >> 3) & 7), b'0' + (c & 7)]);
        } else { v.push(c); }
    }
}

/// Is `t[i]`, or a mount it is on, at a place that no path leads to?
fn out_of_tree(t: &[Mnt], mut i: usize) -> bool {
    for _ in 0..256 {
        if moves::is_out(&t[i].mp) { return true; }
        if t[i].parent == 0 { return false; }
        match t.iter().position(|x| x.id == t[i].parent) { Some(p) => i = p, None => return false }
    }
    false
}

/// [`ns_mountpoint`] of mount `i`, escaped, without memory of its own (the namespace lock is held).
fn push_mountpoint(v: &mut Text, t: &[Mnt], mut i: usize) {
    let (mut chain, mut n) = ([0u32; 256], 0);
    for _ in 0..chain.len() { // a limit on the steps, not only on the names: a `/` mount adds none
        let m = &t[i];
        if m.parent == 0 { break; }
        if &*m.mp != b"/" { chain[n] = i as u32; n += 1; }
        match t.iter().position(|x| x.id == m.parent) { Some(p) => i = p, None => break }
    }
    if n == 0 { v.push(b'/'); }
    for &k in chain[..n].iter().rev() { push_esc(v, &t[k as usize].mp); }
}

/// `/proc/<pid>/mountinfo` (`info`) or `/proc/<pid>/mounts` for a namespace
/// that has a tree; false when `ns` has none (the caller renders ns 0 itself).
/// Mount id (mountinfo's first field) of the first mount in `ns` whose `st_dev` is `dev`, the
/// same dev `render_tree` prints.
pub fn ns_mnt_id_of_dev(ns: NsId, dev: u64) -> Option<u32> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    t.iter().find(|m| m.dev() == dev).map(|m| m.id)
}

pub fn render_tree(ns: NsId, info: bool, out: &mut Text) -> bool {
    let fuse = crate::fuse_shown();
    // `vfs.mnttree=1`, as on Linux: whether the file system is read-only, which a mount of it alone does not say.
    let tree = sched::ns::first_mntns() != 0;
    let mut ro_vols = Vec::new();
    if tree { for v in crate::mounts().filter(|v| v.rdonly) { if fscore::room::push(&mut ro_vols, (v.port, v.fstype)).is_err() { out.set_oom(); return true; } } }
    let g = NS.lock();
    let Some(t) = g.get(&ns).map(|n| &n.mnts) else { return false };
    for (i, m) in t.iter().enumerate() {
        // On a directory that was moved out of the mount it is in: no path to show.
        if out_of_tree(t, i) { continue; }
        let fuse = if m.fstype.starts_with("fuse") { crate::find_mount_port(&m.root).and_then(|p| fuse.iter().find(|f| f.0 == p)) } else { None };
        // (A tmpfs says so in either mode. The built-in trees are never read-only.)
        let fs_ro = if m.fstype == "tmpfs" { ns0::tmpfs_inst_of(&m.root).is_some_and(sb_ro) } else if !tree { m.flags & MNT_RDONLY != 0 }
            else { sb_ro(m.sb) || !ro_vols.is_empty() && crate::find_mount_port(&m.root).is_some_and(|p| ro_vols.contains(&(p, m.fstype))) };
        let dev = m.dev();
        let (dmaj, dmin) = crate::dev_major_minor(dev);
        // Never print the hidden pool: the source of a pool-backed mount is its
        // fstype, and its root is relative to the instance directory.
        let src: &[u8] = if m.device.is_empty() { b"none" }
            else if is_sb_path(&m.device) { m.fstype.as_bytes() } else { &m.device };
        let shown_root: &[u8] = if is_sb_path(&m.root) {
            let mut cnt = 0usize;
            let mut at = m.root.len();
            for (i, &c) in m.root.iter().enumerate() {
                if c == b'/' { cnt += 1; if cnt == 4 { at = i; break; } }
            }
            if at >= m.root.len() { b"/" } else { &m.root[at..] }
        } else if info && tree {
            // As Linux: from the root of the file system, not from where that is.
            match &m.root[crate::fs_root_len(&m.root, m.fstype)..] { b"" => b"/", r => r }
        } else { &m.root };
        if info {
            push_u32(out, m.id);
            out.push(b' ');
            push_u32(out, if m.parent == 0 { m.id } else { m.parent });
            out.push(b' ');
            push_u32(out, dmaj); out.push(b':'); push_u32(out, dmin);
            out.push(b' ');
            push_esc(out, shown_root);
            out.push(b' ');
            push_mountpoint(out, t, i);
            out.push(b' ');
            push_flag_opts(out, m.flags);
            if m.group != 0 { out.extend_from_slice(b" shared:"); push_u32(out, m.group); }
            if m.master != 0 { out.extend_from_slice(b" master:"); push_u32(out, m.master); }
            if m.unbindable { out.extend_from_slice(b" unbindable"); }
            out.extend_from_slice(b" - ");
            out.extend_from_slice(m.fstype.as_bytes());
            out.push(b' ');
            push_esc(out, src);
            out.extend_from_slice(if fs_ro { b" ro" } else { b" rw" });
            if let Some((_, f)) = fuse { f.write(out); }
            out.push(b'\n');
        } else {
            push_esc(out, src);
            out.push(b' ');
            push_mountpoint(out, t, i);
            out.push(b' ');
            out.extend_from_slice(m.fstype.as_bytes());
            out.push(b' ');
            push_flag_opts(out, m.flags | if fs_ro { MNT_RDONLY } else { 0 });
            if let Some((_, f)) = fuse { f.write(out); }
            out.extend_from_slice(b" 0 0\n");
        }
    }
    true
}

// ── Superblock registry ──────────────────────────────────────────────────────

pub struct SbEntry {
    pub id: SbId,
    pub kind: &'static str,
    /// Backing root `/.leandros-sb/<kind>/<n>`.
    pub root: Vec<u8>,
    /// `st_dev`: an anonymous `0:N` from the fscore registry's allocator.
    pub dev: u64,
    pub refs: u32,
    /// Shown as read-only: a tmpfs that was mounted or remounted so. (A volume has it in its entry of the mount table.)
    pub ro: bool,
    /// The user namespace it was made in.
    owner: sched::ns::NsRef,
    /// Called (outside the registry lock) with the backing root when the last
    /// mount node goes.
    pub destroy: Option<fn(&[u8])>,
}

static SB: Mutex<Vec<SbEntry>> = Mutex::new(Vec::new());
static SB_NEXT: AtomicU32 = AtomicU32::new(1);

/// Create a superblock instance of `kind`; returns its id and backing root.
/// Starts with zero references: [`sb_get`] it for each mount node. Ids below
/// 1 are reserved: 0 means "no superblock" (ns-0 synthesized mounts). ENOMEM when the table cannot grow.
pub fn sb_create(kind: &'static str, destroy: Option<fn(&[u8])>) -> Result<(SbId, Vec<u8>), i32> {
    let id = SB_NEXT.fetch_add(1, Ordering::Relaxed);
    let root = sb_path(kind, id);
    sb_add(id, kind, &root, destroy)?;
    Ok((id, root))
}
/// The same with the root `root`, which no other one has.
pub fn sb_create_at(kind: &'static str, root: &[u8], destroy: Option<fn(&[u8])>) -> Result<SbId, i32> {
    let id = SB_NEXT.fetch_add(1, Ordering::Relaxed);
    sb_add(id, kind, root, destroy).map(|()| id)
}
/// The path number `id` in the hidden space of `kind`.
pub fn sb_path(kind: &str, id: u32) -> Vec<u8> {
    let mut root = Vec::with_capacity(SB_ROOT.len() + kind.len() + 12);
    root.extend_from_slice(SB_ROOT);
    root.push(b'/');
    root.extend_from_slice(kind.as_bytes());
    root.push(b'/');
    let mut digits = [0u8; 10]; let mut n = id; let mut d = 0;
    loop { digits[d] = b'0' + (n % 10) as u8; d += 1; n /= 10; if n == 0 { break; } }
    for i in (0..d).rev() { root.push(digits[i]); }
    root
}
fn sb_add(id: SbId, kind: &'static str, root: &[u8], destroy: Option<fn(&[u8])>) -> Result<(), i32> {
    let mut e = SbEntry { id, kind, root: copied(root)?, dev: 0, refs: 0, ro: false, owner: sched::ns::NsRef::get(sched::ns::current_userns()), destroy };
    let mut t = lock_room(&SB, 1)?;
    e.dev = crate::anon_dev_alloc();
    t.push(e);
    Ok(())
}

pub fn sb_get(id: SbId) {
    if id == 0 { return; }
    if let Some(e) = SB.lock().iter_mut().find(|e| e.id == id) { e.refs += 1; }
}

/// Drop one reference; at zero the entry is removed and its destroy hook
/// runs. True when the superblock was destroyed.
pub fn sb_put(id: SbId) -> bool {
    if id == 0 { return false; }
    let dead = {
        let mut t = SB.lock();
        let Some(i) = t.iter().position(|e| e.id == id) else { return false };
        if t[i].refs > 1 { t[i].refs -= 1; None } else { Some(t.remove(i)) }
    };
    // Nobody else knows it any more: when the process is killed while this waits (an overlay writes its files back), it goes on.
    let _run = dead.is_some().then(sched::ksync::must_finish);
    match dead { Some(e) => { crate::anon_dev_free(e.dev); crate::inotify_unmounted(&e.root); if let Some(f) = e.destroy { f(&e.root); } true } None => false }
}

pub fn sb_root(id: SbId) -> Option<Vec<u8>> { SB.lock().iter().find(|e| e.id == id).map(|e| e.root.clone()) }
pub fn sb_dev(id: SbId) -> Option<u64> { SB.lock().iter().find(|e| e.id == id).map(|e| e.dev) }
pub fn sb_ro(id: SbId) -> bool { id != 0 && SB.lock().iter().any(|e| e.id == id && e.ro) }
pub fn sb_set_ro(id: SbId, ro: bool) { if let Some(e) = SB.lock().iter_mut().find(|e| e.id == id) { e.ro = ro; } }
/// Has the caller CAP_SYS_ADMIN over the user namespace that the superblock was made in? Linux asks for it when the file system
/// itself is changed, not one mount of it.
pub fn sb_admin(id: SbId) -> bool {
    let Some(owner) = SB.lock().iter().find(|e| e.id == id).map(|e| e.owner.clone()) else { return false };
    sched::caps::ns_capable_in(owner.id(), sched::caps::CAP_SYS_ADMIN)
}
pub fn sb_refs(id: SbId) -> Option<u32> { SB.lock().iter().find(|e| e.id == id).map(|e| e.refs) }
/// The superblock is on the device `dev`: it has that number, and its own anonymous one is free again.
pub fn sb_set_dev(id: SbId, dev: u64) {
    let old = match SB.lock().iter_mut().find(|e| e.id == id) { Some(e) if e.dev != dev => core::mem::replace(&mut e.dev, dev), _ => return };
    crate::anon_dev_free(old);
}
/// The root of the hidden superblock that the mount at exactly `target` shows.
pub fn sb_root_at(ns: NsId, target: &[u8]) -> Option<Vec<u8>> {
    let sb = { let g = NS.lock(); let t = &g.get(&ns)?.mnts; match walk_idx(t, target)? { (i, off) if off == target.len() => t[i].sb, _ => return None } };
    sb_root(sb)
}
/// What the mount at exactly `target` shows: its superblock (0: none), its backing root and its type.
pub fn shown_by(ns: NsId, target: &[u8]) -> Option<(SbId, Vec<u8>, &'static str)> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    let (i, off) = walk_idx(t, target)?;
    (off == target.len() || target == b"/").then(|| (t[i].sb, t[i].root.to_vec(), t[i].fstype)) // bounded: PATH_MAX
}
/// Is what the mount at exactly `target` shows of the type `fstype`, and of the superblock `sb`?
pub fn shows(ns: NsId, target: &[u8], fstype: &str, sb: SbId) -> bool {
    let g = NS.lock();
    let Some(t) = g.get(&ns).map(|n| &n.mnts) else { return false };
    walk_idx(t, target).is_some_and(|(i, off)| off == target.len() && t[i].fstype == fstype && t[i].sb == sb)
}
/// Where the tree of `ns` shows the whole volume with the backing root `root`: the first such mount that no other one covers.
pub fn volume_name(ns: NsId, root: &[u8]) -> Option<Vec<u8>> {
    let g = NS.lock();
    let t = &g.get(&ns)?.mnts;
    // A built-in tree has a backing path of the same form, but no volume there.
    (0..t.len()).filter(|&i| &t[i].root[..] == root).map(|i| (i, ns_mountpoint(t, i)))
        .find(|(i, at)| walk_idx(t, at).is_some_and(|(k, off)| k == *i && (off == at.len() || &at[..] == b"/"))).map(|(_, at)| at)
}
/// Number of live superblock instances (baseline checks).
pub fn sb_count() -> usize { SB.lock().len() }
/// Anonymous `st_dev` minors of every live superblock (identity checks that
/// must not depend on other tasks' mounts).
pub fn sb_devs() -> Vec<u64> { SB.lock().iter().map(|e| e.dev).collect() }
/// `st_dev` of the hidden superblock whose backing tree contains `p`.
pub fn sb_dev_of_path(p: &[u8]) -> Option<u64> {
    SB.lock().iter().find(|e| p.starts_with(&e.root) && (p.len() == e.root.len() || p[e.root.len()] == b'/')).map(|e| e.dev)
}
/// Take a reference on the hidden superblock whose backing tree contains `p`; the caller gives it back with [`sb_put`].
/// None: `p` is not in the hidden space, or that superblock is already gone.
pub fn sb_get_of_path(p: &[u8]) -> Option<SbId> {
    if !is_sb_path(p) { return None; }
    let mut t = SB.lock();
    let e = t.iter_mut().find(|e| p.starts_with(&e.root) && (p.len() == e.root.len() || p[e.root.len()] == b'/'))?;
    e.refs += 1;
    Some(e.id)
}
/// Does backing path `p` lie in the hidden superblock space?
pub fn is_sb_path(p: &[u8]) -> bool { under(p, SB_ROOT) }
/// `p` is the root of a hidden superblock (or no superblock's path at all, but in that space).
pub fn is_sb_root(p: &[u8]) -> bool {
    is_sb_path(p) && !SB.lock().iter().any(|e| p.len() > e.root.len() && p.starts_with(&e.root) && p[e.root.len()] == b'/')
}

// ── Symlink scan (LINKSCAN) ──────────────────────────────────────────────────

/// Non-following scan of `backing` below `floor` (the mount root): `None` when
/// no component is a symlink, else `(end offset in backing of the link's
/// component, link body)`. With `follow == false` the final component is not
/// examined. Implemented by tmpfs, f2fs, the initrd ramfs and overlay.
pub type LinkScan = fn(backing: &[u8], floor: &[u8], follow: bool) -> Option<(usize, Vec<u8>)>;

static LINKSCANNERS: Mutex<Vec<(Vec<u8>, LinkScan)>> = Mutex::new(Vec::new());

/// Register `f` as the scanner for backing paths under `prefix`.
pub fn register_linkscan(prefix: &[u8], f: LinkScan) {
    let mut t = LINKSCANNERS.lock();
    if let Some(e) = t.iter_mut().find(|e| e.0 == prefix) { e.1 = f; } else { t.push((prefix.to_vec(), f)); }
}

/// Run the scanner owning `backing` (longest registered prefix). `None` when
/// no scanner is registered or the path holds no link.
pub fn linkscan(backing: &[u8], floor: &[u8], follow: bool) -> Option<(usize, Vec<u8>)> {
    let f = { LINKSCANNERS.lock().iter().filter(|e| under(backing, &e.0)).max_by_key(|e| e.0.len()).map(|e| e.1) }?;
    f(backing, floor, follow)
}

// ── Per-call path context (mntns != 0 only) ─────────────────────────────────

/// What the kernel knows about a path buffer handed to the VFS: its namespace
/// path and final mount id. Keyed by THREAD pid (mntns is per-thread; the VFS
/// canonicalizes callers to the tgid, so it cannot be keyed there).
#[derive(Clone)]
pub struct CallCtx { pub ptr: usize, pub ns_path: Vec<u8>, pub mnt_id: u32,
    /// Hidden-dirfd path: the originating mount's flags apply verbatim (no ns translation).
    pub hidden_flags: Option<u8>,
    /// The mount namespace `mnt_id` belongs to when it is not the caller's own
    /// (open of /proc/<pid>/root of a task in another namespace).
    pub ns: Option<u16>,
    /// The mount of the descriptor or program that a /proc link on the way named: its flags apply too, and the new
    /// descriptor belongs to it.
    pub via: Option<crate::MntRec>,
    /// The path is outside the caller's mount tree: how far up `..` leads there.
    pub out: Option<Outside>,
    /// The path is not used any more, or may be out of date: no rename waits for it ([`moves::park`]).
    pub parked: bool }

/// Bounds of a path that no name in the caller's mount tree leads to (below a descriptor from before a chroot or
/// pivot_root). Up to the root of its mount when that is known (`..` stays there), else to the descriptor's directory, and
/// `..` above that is EXDEV. A path equal to `floor` is one object, already resolved. `covers`: where another mount begins;
/// what is under it is not shown, and the mount itself is not reached this way (ENOENT, as on
/// Linux for a mount that is gone). `nosymfollow`: that mount's flag, a link that would be followed is ELOOP. `mnt`: that mount,
/// when it is known; `..` into a directory another mount is on leads into that one.
#[derive(Clone)]
pub struct Outside { pub floor: Vec<u8>, pub is_root: bool, pub covers: Covers, pub nosymfollow: bool, pub mnt: Option<(u16, u32)> }
impl Outside {
    /// One object, already resolved.
    pub fn object(p: &[u8]) -> Outside { Outside { floor: p.to_vec(), is_root: false, covers: Arc::new(Vec::new()), nosymfollow: false, mnt: None } }
}

/// Does backing path `p` lead through one of the links in `/proc/<pid>` that name a file directly (`fd/N`, `exe`, `cwd`,
/// `root`, `map_files/...`, `ns/...`, also below `task/<tid>`)? Such a file is on a mount of its own: the flags of the proc
/// mount are not for it.
pub fn proc_link(p: &[u8]) -> bool {
    let Some(rest) = p.strip_prefix(b"/proc/") else { return false };
    let mut it = rest.split(|&b| b == b'/').filter(|c| !c.is_empty());
    let Some(who) = it.next() else { return false };
    if !(who == b"self" || who == b"thread-self" || who.iter().all(|b| b.is_ascii_digit())) { return false; }
    let mut name = it.next();
    if name == Some(b"task") { it.next(); name = it.next(); }
    match name {
        Some(b"exe" | b"cwd" | b"root") => true,
        Some(b"fd" | b"map_files" | b"ns") => it.next().is_some(),
        _ => false,
    }
}

/// The contexts of each thread. A reader takes a reference under the lock and copies without it, and what a new one needs is
/// allocated before the lock.
struct Noted { parked: bool, c: Arc<CallCtx> }
impl Noted {
    fn copy(e: Option<(bool, Arc<CallCtx>)>) -> Option<CallCtx> { e.map(|(parked, c)| CallCtx { parked, ..(*c).clone() }) }
    fn hold(&self) -> (bool, Arc<CallCtx>) { (self.parked, self.c.clone()) }
}
type CallCtxs = mm::hmap::HMap<Thread, Vec<Noted>, 32>;
/// A thread id as the key within its shard, where the low bits of all are the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Thread(u32);
impl mm::hmap::Key for Thread { fn bits(self) -> usize { self.0 as usize / CC_SHARDS } }
/// Sharded by pid (a global lock + count was written by every path call of every thread in a mount namespace).
#[repr(align(128))]
struct CcShard { n: core::sync::atomic::AtomicUsize, m: Mutex<CallCtxs> }
const CC_SHARDS: usize = 16;
static CALLCTX: [CcShard; CC_SHARDS] = [const { CcShard { n: core::sync::atomic::AtomicUsize::new(0), m: Mutex::new(CallCtxs::new()) } }; CC_SHARDS];

pub fn callctx_set(pid: u32, c: CallCtx) {
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    let (ptr, mut new) = (c.ptr, Some(Noted { parked: c.parked, c: Arc::new(c) }));
    let mut spare = Vec::new();
    loop {
        let want = match sh.m.lock().get_mut(Thread(pid)) {
            Some(v) => {
                // Each lives as long as its buffer. None is dropped for another one: a path without its context would be a path
                // of the backing tree.
                v.retain(|o| o.c.ptr != ptr);
                if fscore::room::fits(v, &mut spare, 1) { v.extend(new.take()); return; }
                v.len() + 1
            }
            None => 0,
        };
        // Only this thread changes its entry.
        if want != 0 { spare = Vec::with_capacity(want * 2); continue; } // bounded: the paths of one call
        let n = mm::hmap::Node::new(Thread(pid), Vec::with_capacity(2)); // bounded: 2
        let mut g = sh.m.lock();
        g.insert(n);
        sh.n.store(g.len(), Ordering::Release);
    }
}

/// Give the context of `ptr` (a new one if there is none) the mount `m` of the link that led to the path.
pub fn callctx_via(pid: u32, ptr: usize, m: crate::MntRec) {
    if let Some(c) = callctx_get(pid, ptr) { return callctx_set(pid, CallCtx { via: Some(m), ..c }); }
    callctx_set(pid, CallCtx { ptr, ns_path: Vec::new(), mnt_id: 0, hidden_flags: Some(0), ns: None, via: Some(m), out: None, parked: false });
}

/// Thread `pid` is gone: one killed while it sleeps in a call never gets to clear what it noted.
pub fn callctx_exit(pid: u32) {
    moves::exit(pid);
    crate::walks::exit(pid);
    crate::waitpin::exit(pid);
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    if sh.n.load(Ordering::Acquire) == 0 { return; }
    let old = { let mut g = sh.m.lock(); let old = g.take(Thread(pid)); sh.n.store(g.len(), Ordering::Release); old };
    drop(old);
}

pub fn callctx_clear(pid: u32, ptr: usize) {
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    if sh.n.load(Ordering::Acquire) == 0 { return; } // nothing registered (see `callctx_get`)
    let mut g = sh.m.lock();
    if let Some(v) = g.get_mut(Thread(pid)) {
        v.retain(|o| o.c.ptr != ptr);
        if v.is_empty() { g.remove(Thread(pid)); }
    }
    sh.n.store(g.len(), Ordering::Release);
}

/// May thread `pid` have noted anything? False: certainly not.
#[inline]
pub fn callctx_any(pid: u32) -> bool { CALLCTX[pid as usize % CC_SHARDS].n.load(Ordering::Acquire) != 0 }
/// What thread `pid` noted for a buffer that holds the path `p`, for a server that was handed the path and not the buffer.
pub fn callctx_of_path(pid: u32, p: &[u8]) -> Option<CallCtx> {
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    if sh.n.load(Ordering::Acquire) == 0 { return None; }
    // A noted buffer is NUL-terminated and lives as long as its note, both of this thread.
    let is = |ptr: usize| ptr >= 4096 && p.iter().chain(&[0]).enumerate().all(|(i, &b)| unsafe { *((ptr + i) as *const u8) } == b);
    let e = sh.m.lock().get(Thread(pid)).and_then(|v| v.iter().rev().find(|o| is(o.c.ptr)).map(Noted::hold));
    Noted::copy(e)
}
/// Does a path of `pid`'s call lie in an alias mount of namespace 0?
pub fn callctx_in_alias(pid: u32) -> bool {
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    if sh.n.load(Ordering::Acquire) == 0 { return false; }
    let ids = sh.m.lock().get(Thread(pid)).map_or([0; 4], |v| { let mut a = [0; 4]; for (o, n) in a.iter_mut().zip(v) { if n.c.hidden_flags.is_some() { *o = n.c.mnt_id; } } a });
    ids.iter().any(|&i| ns0::is_alias(i))
}

/// The namespace whose renames concern the path `ptr` of the calling thread, for [`moves::gen`] and [`moves::gate`].
pub fn callctx_moves(ptr: usize) -> NsId {
    let (pid, own) = (sched::current_pid(), sched::current_mntns());
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    if sh.n.load(Ordering::Acquire) == 0 { return own; }
    let far = |c: &CallCtx| c.out.is_some() || c.ns.map_or(false, |n| n != own);
    if sh.m.lock().get(Thread(pid)).map_or(false, |v| v.iter().any(|o| o.c.ptr == ptr && far(&o.c))) { moves::ANY } else { own }
}

pub fn callctx_get(pid: u32, ptr: usize) -> Option<CallCtx> { Noted::copy(callctx_ref(pid, ptr)) }
/// [`callctx_get`] without a copy of the paths. The first value says whether the note is parked, not the field.
pub fn callctx_ref(pid: u32, ptr: usize) -> Option<(bool, Arc<CallCtx>)> {
    let sh = &CALLCTX[pid as usize % CC_SHARDS];
    // Entries are set by the VFS on this pid's own thread before the walk, so a zero count is exact.
    if sh.n.load(Ordering::Acquire) == 0 { return None; }
    sh.m.lock().get(Thread(pid)).and_then(|v| v.iter().find(|o| o.c.ptr == ptr).map(Noted::hold))
}
/// [`callctx_ref`] for a reader that does not ask whether the note is parked.
pub fn callctx_look(pid: u32, ptr: usize) -> Option<Arc<CallCtx>> { callctx_ref(pid, ptr).map(|(_, c)| c) }

// ── Kernel selftest (reachable as /proc/mntselftest) ────────────────────────

fn mk(id: u32, parent: u32, mp: &[u8], root: &[u8], sb: SbId) -> Result<Mnt, i32> {
    Ok(Mnt { id, made: 0, parent, mp: boxed(mp)?, root: boxed(root)?, sb, flags: 0, locked: 0, group: 0, master: 0,
             unbindable: false, over_root: false, fstype: "test", device: boxed(b"t")?, opts: Box::default(), pin: None, vgen: 0 })
}

/// Walk/reverse/copy/registry checks on a synthetic tree in a scratch
/// namespace id. Returns `(case, passed)` rows.
pub fn selftest() -> Vec<(&'static str, bool)> {
    let mut out: Vec<(&'static str, bool)> = Vec::new();
    let ns: NsId = 0xFFF0;
    // The mounts below have the ids 1 to 8, which nobody may have been given yet: the copy made of them has to get others.
    let _ = alloc_mnt_ids(16);
    let mk = |id, parent, mp: &[u8], root: &[u8], sb| mk(id, parent, mp, root, sb).expect("mntselftest");
    let Ok((sb1, r1)) = sb_create("tmpfs", None) else { return alloc::vec![("sb_create", false)] };
    sb_get(sb1);
    let mut r1d = r1.clone(); r1d.extend_from_slice(b"/d");
    // root(/ -> /) ; tmpfs at /a ; file bind at /a/f -> /etc/hosts ; nested at /a/d/n ; overmount on /a
    let t = alloc::vec![
        mk(1, 0, b"/", b"/", 0),
        mk(2, 1, b"/a", &r1, sb1),
        mk(3, 2, b"/f", b"/etc/hosts", 0),
        mk(4, 2, b"/d/n", b"/srv/n", 0),
    ];
    NS.edit().insert(ns, MntNs { owner_user: 0, mnts: t, seq: 0 });
    let chk = |p: &[u8], want: &[u8]| translate(ns, p).map(|x| x.backing == want).unwrap_or(false);
    out.push(("walk_root", chk(b"/x/y", b"/x/y")));
    out.push(("walk_mount", chk(b"/a/q", &join(&r1, b"/q"))));
    out.push(("walk_mount_exact", chk(b"/a", &r1)));
    out.push(("walk_file_bind", chk(b"/a/f", b"/etc/hosts")));
    out.push(("walk_nested", chk(b"/a/d/n/z", b"/srv/n/z")));
    out.push(("walk_boundary", chk(b"/ab", b"/ab")));
    out.push(("walk_prefix_len", translate(ns, b"/a/d/n/z").map(|x| x.ns_prefix_len == 6 && x.mnt_id == 4).unwrap_or(false)));
    out.push(("reverse_roundtrip", reverse(ns, b"/srv/n/z", 0).as_deref() == Some(&b"/a/d/n/z"[..])));
    out.push(("reverse_file_bind", reverse(ns, b"/etc/hosts", 0).as_deref() == Some(&b"/a/f"[..])));
    // overmount: a second mount stacked on /a hides the first
    with_ns(ns, |n| n.mnts.push(mk(5, 1, b"/a", b"/over", 0)));
    out.push(("overmount_top", chk(b"/a/q", b"/over/q")));
    out.push(("overmount_hides_children", chk(b"/a/f", b"/over/f")));
    with_ns(ns, |n| n.mnts.push(mk(6, 5, b"/", b"/over2", 0)));
    out.push(("overmount_stacked_on_root", chk(b"/a/x", b"/over2/x")));
    // a mount above an older mount point covers it, for the walk and for what works on the mount itself
    with_ns(ns, |n| { n.mnts.push(mk(7, 1, b"/c/d", b"/old", 0)); n.mnts.push(mk(8, 1, b"/c", b"/new", 0)); });
    out.push(("covered_mount_point", chk(b"/c/d/x", b"/new/d/x")
        && with_ns(ns, |n| walk_idx(&n.mnts, b"/c/d").map(|(i, l)| (n.mnts[i].id, l)) == Some((8, 2))).unwrap_or(false)));
    // a disk on `/`: the built-in trees and what is on them come along, other mounts are covered; and back
    {
        let mut t = alloc::vec![mk(1, 0, b"/", b"/", 0), mk(2, 1, b"/proc", b"/proc", 0), mk(3, 1, b"/run", b"/run", 0), mk(4, 3, b"/user", b"/u", 0),
            mk(5, 1, b"/srv", b"/s", 0), mk(6, 1, b"/process", b"/p", 0), mk(7, 1, b"/", b"/disk", 0)];
        let is = |t: &[Mnt], p: &[u8], want: &[u8]| walk(t, p).is_some_and(|x| x.backing == want);
        let n = carry(&mut t, 1, 7);
        out.push(("carry_to_new_root", n == 2 && is(&t, b"/proc/1", b"/proc/1") && is(&t, b"/run/user/x", b"/u/x")
            && is(&t, b"/srv/a", b"/disk/srv/a") && is(&t, b"/process", b"/disk/process") && is(&t, b"/", b"/disk")));
        carry(&mut t, 7, 1);
        t.pop();
        out.push(("carry_back", is(&t, b"/run/user/x", b"/u/x") && is(&t, b"/srv/a", b"/s/a") && is(&t, b"/", b"/")));
    }
    prop::selftest(&mut out);
    // copy keeps shape, new ids, sb refs
    let dst: NsId = 0xFFF1;
    let before = sb_refs(sb1);
    let ok = copy(ns, dst, 0, true).is_ok();
    // /a is overmounted by now, so the copy shows the same top-of-stack view.
    let same = translate(dst, b"/a/d/n/z").map(|x| x.backing == b"/over2/d/n/z" && x.mnt_id != 6).unwrap_or(false);
    out.push(("copy_shape", ok && same && chk(b"/a/x", b"/over2/x")));
    out.push(("copy_sb_ref", sb_refs(sb1) == before.map(|b| b + 1)));
    out.push(("copy_locked", with_ns(dst, |n| n.mnts.iter().all(|m| m.locked & LOCK_MNT != 0)).unwrap_or(false)));
    out.push(("private_clone", private_clone(ns, b"/x").map_or(false, |x| x.0 == 1 && x.2 == b"/x") && private_clone(ns, b"/").is_ok()));
    out.push(("private_clone_locked", private_clone(dst, b"/") == Err(-22) && private_clone(dst, b"/x").is_ok()));
    release(dst);
    out.push(("release_sb_ref", sb_refs(sb1) == before));
    // registry
    out.push(("sb_root_hidden", is_sb_path(&r1) && !is_sb_path(b"/.leandros-sbx") && r1.starts_with(SB_ROOT)));
    let _ = r1d;
    release(ns);
    out.push(("sb_destroyed_with_tree", sb_refs(sb1).is_none()));
    // linkscan dispatch: longest prefix wins
    fn s_a(_: &[u8], _: &[u8], _: bool) -> Option<(usize, Vec<u8>)> { Some((1, b"A".to_vec())) }
    fn s_b(_: &[u8], _: &[u8], _: bool) -> Option<(usize, Vec<u8>)> { Some((2, b"B".to_vec())) }
    register_linkscan(b"/.mnttest-ls", s_a);
    register_linkscan(b"/.mnttest-ls/in", s_b);
    out.push(("linkscan_longest_prefix", linkscan(b"/.mnttest-ls/in/x", b"/", true).map(|r| r.0 == 2).unwrap_or(false)
        && linkscan(b"/.mnttest-ls/x", b"/", true).map(|r| r.0 == 1).unwrap_or(false)));
    LINKSCANNERS.lock().retain(|e| !e.0.starts_with(b"/.mnttest-ls"));
    let l = |p: &[u8]| proc_link(p);
    out.push(("proc_link", l(b"/proc/self/fd/0") && l(b"/proc/12/exe") && l(b"/proc/12/task/13/fd/4") && l(b"/proc/self/cwd/x")
        && !l(b"/proc/self/fd") && !l(b"/proc/self/status") && !l(b"/proc/sys/fd/0") && !l(b"/proc/self/task/3") && !l(b"/procx/self/exe")));
    // callctx keyed by pid
    callctx_set(7777, CallCtx { ptr: 5, ns_path: b"/x".to_vec(), mnt_id: 9, hidden_flags: None, ns: None, via: None, out: None, parked: false });
    let g = callctx_get(7777, 5).map(|c| c.mnt_id == 9).unwrap_or(false) && callctx_get(7778, 5).is_none();
    callctx_clear(7777, 5);
    out.push(("callctx", g && callctx_get(7777, 5).is_none()));
    moves::selftest(&mut out);
    out
}

/// The ns-0 table: alias mounts and binds (the former alias.rs).
pub mod ns0 {
// Alias mounts: `proc`, `devtmpfs`, `sysfs` and bind mounts.
//
// LeandrOS has a single filesystem namespace in which `/proc`, `/dev` and
// the synthesized parts of `/sys` are not mounts but path prefixes the VFS
// recognises (`should_lookup_ramfs`). A chroot therefore saw none of them:
// inside a jail at `/root/sysroot`, `/proc/self/exe` became the host path
// `/root/sysroot/proc/self/exe`, which lands on the jail's empty f2fs
// directory.
//
// An alias entry maps a host-absolute *mount point* onto a host-absolute
// *source* prefix: `mount -t proc proc /root/sysroot/proc` adds
// `/root/sysroot/proc -> /proc`, `mount --bind /dev /root/sysroot/dev` adds
// `/root/sysroot/dev -> /dev`. The kernel's path resolution produces the
// namespace path (which is what `..`, the chroot floor, the cwd and getcwd
// work on) and then rewrites it through [`translate`] right before the VFS
// sees it, the same point at which Linux would cross into the mounted
// filesystem during the walk. Paths reported back to userspace
// (`/proc/self/fd/N`, `/proc/self/exe`, `fchdir`) go through [`reverse`] so
// they read as the caller sees them.
//
// The table is global (there are no mount namespaces), small, and empty on
// a normal boot: `ACTIVE` lets every path operation skip the lock then.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use fscore::room::{copy, gather, grown, lock_room, push, Long, Table};
use spin::Mutex;

/// Upper bound on alias mounts (one jail typically needs three or four).
pub const MAX_ALIASES: usize = 100_000; // Linux fs.mount-max (lane taskmax; was 64)

pub struct Alias {
    /// Host-absolute mount point, normalised, no trailing slash.
    pub mountpoint: Vec<u8>,
    /// Host-absolute source prefix the mount point stands for.
    pub source: Vec<u8>,
    /// `proc`, `devtmpfs`, `sysfs`, or the source's fstype for a bind mount.
    pub fstype: &'static str,
    /// The `mount(2)` source string, for /proc/mounts.
    pub device: Vec<u8>,
    /// Per-mount `MNT_RDONLY | MNT_NODEV | MNT_NOEXEC` (enforced like a non-zero namespace's mount); nosuid is `suid`.
    pub flags: u8,
    /// The mount's id (`next_id`), what fds record.
    pub gen: u32,
    /// See [`made`].
    pub made: u64,
    /// Set-ID bits are honoured below this mount (a further mount of an f2fs volume made without nosuid). Every other
    /// alias mount is nosuid.
    pub suid: bool,
    /// Which of the mounts found below `source` are mounts of their own here too, with their own flags: those whose
    /// registry id is not lower. See [`holds`].
    pub below: u32,
}

/// The backing paths below the namespace-0 mount `id` (None, or one that is gone: the whole tree) where a further mount begins.
pub fn covers(id: Option<u32>) -> super::Covers {
    let own = SELF_BINDS.lock().clone();
    let t = ALIASES.lock();
    let (mp, src): (&[u8], &[u8]) = t.iter().find(|a| Some(a.gen) == id).map(|a| (&a.mountpoint[..], &a.source[..]))
        .or_else(|| own.iter().find(|m| Some(m.2) == id).map(|m| (&m.0[..], &m.0[..]))).unwrap_or((b"/", b"/"));
    super::Arc::new(t.iter().map(|a| &a.mountpoint[..]).chain(own.iter().map(|m| &m.0[..])).filter(|p| *p != mp && under(p, mp))
        .map(|p| rebase(p, mp, src).into_boxed_slice()).collect())
}

/// (mount point, source) of the alias mounts.
type Names = Vec<(Vec<u8>, Vec<u8>)>;
fn names() -> Result<Names, i32> {
    if ACTIVE.load(Ordering::Acquire) == 0 { return Ok(Vec::new()); }
    copy_of(&ALIASES, |a| Ok((copy(&a.mountpoint)?, copy(&a.source)?)))
}
fn own_names() -> Result<Vec<Vec<u8>>, i32> {
    if SELF_N.load(Ordering::Acquire) == 0 { return Ok(Vec::new()); }
    copy_of(&SELF_BINDS, |m| copy(&m.0))
}

/// The backing path of the mount point `mp` (that of `t[skip]`), and the aliases its name leads through.
fn place_of(t: &[(Vec<u8>, Vec<u8>)], skip: Option<usize>, mp: &[u8]) -> (Vec<u8>, Vec<usize>) {
    if super::moves::is_out(mp) { return (mp[1..].to_vec(), Vec::new()); } // bounded: PATH_MAX
    let (mut cur, mut hops) = (mp.to_vec(), Vec::new()); // bounded: PATH_MAX
    for _ in 0..8 {
        let best = t.iter().enumerate().filter(|(i, a)| Some(*i) != skip && under(&cur, &a.0) && !hops.contains(i))
            .max_by_key(|(_, a)| a.0.len());
        let Some((i, a)) = best else { break };
        cur = rebase(&cur, &a.0, &a.1);
        hops.push(i);
    }
    (cur, hops)
}
/// Counts the changes to the mounts of namespace 0.
static CHANGES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub fn gen() -> u64 { CHANGES.load(Ordering::SeqCst) }
/// The tables have changed (their lock may be held).
fn changed() { CHANGES.fetch_add(1, Ordering::SeqCst); fscore::vfast::bump(); }

/// The backing paths of all mount points.
fn points() -> Result<Vec<Vec<u8>>, i32> {
    let (own, t) = (own_names()?, names()?);
    Ok(own.iter().map(|m| place_of(&t, None, m).0).chain((0..t.len()).map(|i| place_of(&t, Some(i), &t[i].0).0)).collect())
}
/// The backing path of the directory that a mount at the name `mp` stands on, whatever is mounted there already.
pub fn stand(mp: &[u8]) -> Vec<u8> {
    let cut = mp.iter().rposition(|&c| c == b'/').unwrap_or(0);
    let up = if cut == 0 { &b"/"[..] } else { &mp[..cut] };
    let mut v = translate(up).unwrap_or_else(|| up.to_vec()); // bounded: PATH_MAX
    if v == b"/" { v.clear(); }
    v.extend_from_slice(&mp[cut..]);
    v
}
/// The same and the sources: what a rename of a directory above takes along.
pub fn places() -> Result<Vec<Vec<u8>>, i32> {
    let mut v = points()?;
    v.extend(names()?.into_iter().map(|a| a.1));
    Ok(v)
}
/// Is one of the names a mount point here?
pub fn busy(pairs: &[super::moves::Pair]) -> Result<bool, i32> { Ok(points()?.iter().any(|p| pairs.iter().any(|q| q.is(p)))) }
/// Is a mount point or the source of a mount at one of the names or below?
pub fn touches(pairs: &[super::moves::Pair]) -> Result<bool, i32> { Ok(places()?.iter().any(|p| pairs.iter().any(|q| q.has(p)))) }

/// What a rename changes in the tables of namespace 0, worked out without their locks, for the state `gen` of the tables.
pub struct Plan { gen: u64, dead: Vec<Vec<u8>>, aliases: Names, binds: Names, props: Names, at_props: Vec<(Option<usize>, Option<usize>)>, left: Vec<(u32, Vec<u8>)>, none: bool }

/// The directories `pairs` were renamed: their mounts and the sources of mounts go with them.
pub fn plan(pairs: &[super::moves::Pair], exchange: bool, late: bool) -> Result<Plan, i32> {
    let mut plan = Plan { gen: gen(), dead: Vec::new(), aliases: Vec::new(), binds: Vec::new(), props: Vec::new(), at_props: Vec::new(), left: Vec::new(), none: false };
    let go = |p: &[u8]| super::moves::place(pairs, exchange, p).map(|n| n.map(|b| b.into_vec()));
    // Open files of mounts that are gone keep the path of the mount's root.
    let mut left: Vec<(u32, Vec<u8>)> = Vec::new();
    loop {
        let mut need = 0;
        {
            let m = MREFS.lock();
            left.clear();
            for (id, r) in m.iter().filter_map(|(id, d)| d.1.as_ref().map(|l| (id, &l.1))) {
                if !pairs.iter().any(|q| q.has(r)) { continue; }
                need += 1;
                if left.len() < left.capacity() { left.push((id, copy(r)?)); }
            }
        }
        if need <= left.len() { break; }
        left = fscore::room::grown(need)?;
    }
    for (id, r) in left { if let Some(n) = go(&r)? { push(&mut plan.left, (id, n))?; } }
    if ACTIVE.load(Ordering::Acquire) == 0 && SELF_N.load(Ordering::Acquire) == 0 { plan.none = true; return Ok(plan); }
    let (own, old) = (own_names()?, names()?);
    let props: Vec<Vec<u8>> = { let p = super::PROP0.lock(); let mut v = Vec::new(); for (k, _) in p.iter() { push(&mut v, copy(k)?)?; } v };
    // Those that others are below come first: a name leads through their new ones.
    let mut order: Vec<usize> = (0..old.len()).collect();
    order.sort_by_key(|&i| old[i].0.len());
    let mut new: Names = Vec::new();
    for a in &old { push(&mut new, (copy(&a.0)?, match go(&a.1)? { Some(s) => s, None => copy(&a.1)? }))?; }
    let name = |new: &[(Vec<u8>, Vec<u8>)], at: Vec<u8>, hops: &[usize]| -> Result<Vec<u8>, i32> {
        let mut at = go(&at)?.unwrap_or(at);
        for &h in hops.iter().rev() {
            if !under(&at, &new[h].1) { at.insert(0, b'/'); break; }
            at = rebase(&at, &new[h].1, &new[h].0);
        }
        Ok(at)
    };
    let gone = |at: &[u8]| !exchange && !late && pairs.iter().any(|q| at == &q.new[..]);
    for i in order {
        let (at, hops) = place_of(&old, Some(i), &old[i].0);
        if gone(&at) { push(&mut plan.dead, copy(&old[i].0)?)?; continue; }
        let out = super::moves::is_out(&old[i].0);
        new[i].0 = name(&new, at, &hops)?;
        if out { new[i].0.insert(0, b'/'); }
    }
    for (list, res) in [(&own, &mut plan.binds), (&props, &mut plan.props)] {
        for p in list {
            let n = match old.iter().position(|a| a.0 == *p) { Some(i) => copy(&new[i].0)?, None => {
                let (at, hops) = place_of(&old, None, p);
                let mut n = name(&new, at, &hops)?;
                if super::moves::is_out(p) { n.insert(0, b'/'); }
                n
            } };
            if n != *p { push(res, (copy(p)?, n))?; }
        }
    }
    for m in own.iter() { if gone(&place_of(&old, None, m).0) { push(&mut plan.dead, copy(m)?)?; } }
    plan.at_props.try_reserve_exact(plan.props.len()).map_err(|_| -12)?;
    plan.aliases = new;
    Ok(plan)
}

/// Carry the plan out, without taking memory. None: the tables have changed since, plan again. Returns the mounts on a directory that was replaced (by a
/// task of another namespace): the caller removes them, when it holds no lock.
pub fn moved(plan: Plan) -> Option<Vec<Vec<u8>>> {
    let Plan { gen: at, dead, aliases, mut binds, props, mut at_props, left, none } = plan;
    {
        let (mut t, mut own) = (ALIASES.lock(), SELF_BINDS.lock());
        if gen() != at || none != (t.is_empty() && own.is_empty()) || !none && t.len() != aliases.len() { return None; }
        for (a, n) in t.iter_mut().zip(aliases) {
            if dead.contains(&a.mountpoint) { continue; }
            NAMES.remove(&a.mountpoint);
            NAMES.add(&n.0);
            (a.mountpoint, a.source) = n;
        }
        // (Each once: two that change places have each other's names.)
        for m in own.iter_mut() {
            let Some((old, new)) = binds.iter_mut().find(|b| b.0 == m.0).filter(|b| !dead.contains(&b.0)) else { continue };
            NAMES.remove(old);
            NAMES.add(new);
            m.0 = core::mem::take(new);
        }
        changed();
    }
    { let mut m = MREFS.lock(); for (id, root) in left { if let Some(l) = m.get_mut(id).and_then(|d| d.1.as_mut()) { l.1 = root; } } }
    // Where they are first: the new names are not in order until all are in.
    let mut p = super::PROP0.lock();
    for (o, n) in props.iter() { at_props.push((super::prop_at(&p, o).ok(), super::prop_at(&p, n).ok())); }
    // (What has a new name already is left of a mount that is gone, or moves too. No path is empty.)
    for i in at_props.iter().filter_map(|a| a.1) { p[i].0.clear(); }
    for (a, (_, n)) in at_props.iter().zip(props) { if let Some(i) = a.0 { p[i].0 = n; } }
    p.retain(|e| !e.0.is_empty());
    p.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    drop(p);
    Some(dead)
}

/// The per-mount flags ns-0 mounts can carry and the VFS/exec paths enforce.
pub const ENFORCED: u8 = super::MNT_RDONLY | super::MNT_NODEV | super::MNT_NOEXEC;

/// What a path that leads through a mount carries on to the VFS, and what an open file keeps of its mount.
const CARRIED: u8 = ENFORCED | super::MNT_NOSUID | super::MNT_NOATIME | super::MNT_NOSYMFOLLOW;
impl Alias {
    fn kept(&self) -> u8 { self.flags & CARRIED | if self.suid { 0 } else { super::MNT_NOSUID } }
}

static ALIASES: Mutex<Vec<Alias>> = Mutex::new(Vec::new());
/// The names of the mount points of both tables.
pub static NAMES: fscore::registry::LastNames = fscore::registry::LastNames::new();
/// Mount points created by binding a path onto itself: `(path, flags, id, below, made)`, the last three as in [`Alias`].
static SELF_BINDS: Mutex<Vec<(Vec<u8>, u8, u32, u32, u64)>> = Mutex::new(Vec::new());
/// `SELF_BINDS.len()`, kept next to every push/remove so lookups skip the lock while it is empty.
static SELF_N: AtomicUsize = AtomicUsize::new(0);
/// Mounts some open file description was opened under: id -> `(refs, left)`.
/// `left` is None while the mount is live and holds its flags once it was
/// removed/replaced, with the backing path of its root, so an fd opened under it keeps them (Linux keeps the
/// detached vfsmount alive until its last reference drops). An entry exists
/// exactly while `refs > 0`: the last `mnt_unref` frees it.
static MREFS: Mutex<Table<(u32, Option<(u8, Vec<u8>)>)>> = Mutex::new(Table::new());

/// Is a file mapped that was opened through mount `id`? Set by the kernel, which keeps the mappings.
pub static MAPPED: spin::Once<fn(u32) -> bool> = spin::Once::new();
/// The id of a new mount: a counter of its own (mount namespaces have theirs), without the highest values, and never one that a
/// mount, an open file or a mapping still has. Call it without the tables' locks.
fn next_id() -> u32 {
    static IDS: fscore::sbid::Round = fscore::sbid::Round::new(0x7fff_fff0);
    0x8000_0000 | IDS.take(|n| {
        let id = 0x8000_0000 | n;
        // One lock after the other: the last question takes address spaces.
        let mount = ALIASES.lock().iter().any(|a| a.gen == id);
        let mount = mount || { let t = SELF_BINDS.lock(); t.iter().any(|m| m.2 == id) };
        let file = mount || { let t = MREFS.lock(); t.get(id).is_some() };
        file || MAPPED.get().map_or(false, |f| f(id))
    })
}
/// When a mount is made, for [`made`]: one more than the shared count, so that every cwd and root set before is older.
fn made_now() -> u64 { sched::mount_ids(1) + 1 }
/// What `sched::cwd_or_root_in` wants to know of the mount `id`: 0 when there is none.
pub fn made(id: u32) -> u64 {
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id) { return a.made; }
    SELF_BINDS.lock().iter().find(|m| m.2 == id).map_or(0, |m| m.4)
}
/// Is `id` an ns-0 mount generation id? (`MNT_GONE` is none.)
pub fn is_gen(id: u32) -> bool { id & 0x8000_0000 != 0 && id != crate::MNT_GONE.1 }
/// An open file description now holds a reference on ns-0 mount `id`.
pub fn mnt_ref(id: u32) {
    if !is_gen(id) { return; }
    let mut d = MREFS.lock();
    if let Some(e) = d.get_mut(id) { e.0 += 1; } else { d.insert(id, (1, None)); }
}
/// `mnt_ref`, for a file that resolved its path to mount `id` (flags `mfl`
/// at resolution) and takes the reference only now. If the mount was
/// removed in between, `detach` found no record to stamp, so the fd would
/// lose its flags; re-validate after taking the reference and stamp them.
pub fn mnt_ref_at(id: u32, mfl: u8) {
    if !is_gen(id) { return; }
    mnt_ref(id);
    let mfl = mfl & CARRIED;
    if mfl == 0 { return; }
    // Stamp unconditionally: while the mount is live `flags_by_id` reads the
    // live flags first, and `detach` (which may already have run, or may be
    // about to) overwrites this with the flags at removal. This also covers
    // `detach` running before the mount leaves ALIASES.
    if let Some(e) = MREFS.lock().get_mut(id) { if e.1.is_none() { e.1 = Some((mfl, Vec::new())); } }
}
/// The reference `mnt_ref` took is gone; the last one frees the record.
pub fn mnt_unref(id: u32) {
    if !is_gen(id) { return; }
    let mut d = MREFS.lock();
    if let Some(e) = d.get_mut(id) {
        e.0 -= 1;
        if e.0 == 0 { d.remove(id); }
    }
}
/// Live records (for the leak check in /proc/mntselftest).
pub fn mrefs_len() -> usize { MREFS.lock().len() }
/// The mount `id` with the backing root `root` goes.
fn detach(id: u32, flags: u8, root: &[u8]) {
    let flags = flags & CARRIED;
    let mut d = MREFS.lock();
    if let Some(e) = d.get_mut(id) { if flags != 0 || e.1.is_some() || super::is_door_path(root) {
        // (Without memory the root is not known: then no link below such a file is followed on a nosymfollow mount.)
        let mut at = Vec::new();
        if at.try_reserve_exact(root.len()).is_ok() { at.extend_from_slice(root); }
        e.1 = Some((flags, at));
    } }
}
/// Number of ns-0 mounts (aliases + self-binds) with nonzero flags.
static FLAGGED: AtomicUsize = AtomicUsize::new(0);

fn recount() {
    // Counted and stored under both locks: of two changes at once, the one that stores last has seen the other.
    let (a, s) = (ALIASES.lock(), SELF_BINDS.lock());
    let n = a.iter().filter(|a| a.flags != 0).count() + s.iter().filter(|m| m.1 != 0).count();
    FLAGGED.store(n, Ordering::Release);
    let no = |f: u8| f & super::MNT_NOSYMFOLLOW != 0;
    let any = a.iter().any(|a| no(a.flags)) || s.iter().any(|m| no(m.1));
    if any || crate::own_flags() & 4 != 0 { crate::own_flags_set(4, if any { 4 } else { 0 }); }
}

/// The backing path of the root of the ns-0 mount with identity `id`, also of one that is gone while files opened through it
/// are not.
pub fn source_of(id: u32) -> Option<Vec<u8>> {
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id) { return Some(a.source.clone()); }
    if let Some(m) = SELF_BINDS.lock().iter().find(|m| m.2 == id) { return Some(m.0.clone()); }
    MREFS.lock().get(id).and_then(|d| d.1.as_ref()).filter(|g| !g.1.is_empty()).map(|g| g.1.clone())
}

/// Flags of the ns-0 mount whose mount point is the longest prefix of
/// namespace path `p` (0 when none). Lock-free when no mount carries flags.
pub fn flags_at(p: &[u8]) -> u8 {
    if FLAGGED.load(Ordering::Acquire) == 0 { return 0; }
    let mut best: Option<(usize, u8)> = None;
    for a in ALIASES.lock().iter() {
        if under(p, &a.mountpoint) && best.map_or(true, |b| a.mountpoint.len() >= b.0) { best = Some((a.mountpoint.len(), a.flags)); }
    }
    for m in SELF_BINDS.lock().iter() {
        if under(p, &m.0) && best.map_or(true, |b| m.0.len() >= b.0) { best = Some((m.0.len(), m.1)); }
    }
    best.map_or(0, |b| b.1 & ENFORCED)
}

/// Every flag recorded for the ns-0 mount at exactly `mountpoint`, for /proc/mounts: [`ENFORCED`] and the atime mode.
pub fn shown_flags(mountpoint: &[u8]) -> u8 {
    if FLAGGED.load(Ordering::Acquire) == 0 { return 0; }
    if let Some(a) = ALIASES.lock().iter().find(|a| a.mountpoint == mountpoint) { return a.flags; }
    SELF_BINDS.lock().iter().find(|m| m.0.as_slice() == mountpoint).map_or(0, |m| m.1)
}

/// [`shown_flags`] of the mount `id`.
pub fn shown_flags_of(id: u32) -> u8 {
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id) { return a.flags; }
    SELF_BINDS.lock().iter().find(|m| m.2 == id).map_or(0, |m| m.1)
}

/// `(identity, flags)` of the ns-0 mount whose mount point is the longest
/// prefix of namespace path `p`; None when `p` lies in no alias/bind mount.
pub fn mount_at(p: &[u8]) -> Option<(u32, u8)> {
    // Nothing mounted in namespace 0 besides the boot tables: no lock, no scan.
    if ACTIVE.load(Ordering::Acquire) == 0 && SELF_N.load(Ordering::Acquire) == 0 { return None; }
    let mut best: Option<(usize, u32, u8)> = None;
    for a in ALIASES.lock().iter() {
        if under(p, &a.mountpoint) && best.map_or(true, |b| a.mountpoint.len() >= b.0) { best = Some((a.mountpoint.len(), a.gen, a.kept())); }
    }
    for m in SELF_BINDS.lock().iter() {
        if under(p, &m.0) && best.map_or(true, |b| m.0.len() >= b.0) { best = Some((m.0.len(), m.2, m.1)); }
    }
    best.map(|b| (b.1, b.2 & CARRIED))
}

/// Is something mounted on the name `path`, a backing path without links in its directory, by whatever name the directory was
/// reached? What a rename or rmdir of the name asks (Linux `is_local_mountpoint`).
pub fn mounted_on(path: &[u8]) -> bool {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    if !any() || !NAMES.may_have(name) { return false; }
    let own = crate::own_path(path);
    let ends = |p: &[u8]| p.len() > name.len() && p.ends_with(name) && p[p.len() - name.len() - 1] == b'/';
    let mut n = 0usize;
    loop {
        // One at a time: `translate` takes the locks.
        let mut left = n;
        let mut nth = |p: &[u8]| ends(p) && { left = left.wrapping_sub(1); left == usize::MAX };
        let found = ALIASES.lock().iter().find(|a| nth(&a.mountpoint)).map(|a| (a.mountpoint.clone(), a.made));
        let Some((mp, at)) = found.or_else(|| SELF_BINDS.lock().iter().find(|m| nth(&m.0)).map(|m| (m.0.clone(), m.4))) else { return false };
        n += 1;
        let dir = crate::ns0_parent(&mp);
        // Covered, with the directory it is in, by a later mount.
        if mount_at(dir).is_some_and(|m| made(m.0) > at) { continue; }
        let dir = translate(dir).unwrap_or_else(|| dir.to_vec()); // bounded: PATH_MAX
        if *crate::own_path(&crate::path_join(&dir, name)) == *own { return true; }
    }
}

/// Is there a mount in namespace 0 that a symbolic link could lead to?
pub fn any() -> bool { ACTIVE.load(Ordering::Acquire) != 0 || SELF_N.load(Ordering::Acquire) != 0 }
/// Is `id` a mount that shows its source at another place?
pub fn is_alias(id: u32) -> bool { is_gen(id) && ALIASES.lock().iter().any(|a| a.gen == id) }

/// Is what backing path `backing` names, reached through the ns-0 mount `id`, on that mount? The flags of `id` are for
/// that only. A file system mounted on a directory below the mount (a disk at /mnt/t/d, where /mnt/t is a tmpfs or a bind
/// mount) has flags of its own, and a `/proc` link names a file of another mount.
///
/// Such a file system may also be there since before `id` was made. Linux does not show it below a bind mount without
/// MS_REC; here it is seen all the same, and has the flags of `id`, so that a read-only bind mount stays read-only.
pub fn holds(id: u32, backing: &[u8]) -> bool {
    if super::proc_link(backing) { return false; }
    let (plen, made) = crate::route_mount(backing);
    let on = |src: &[u8], below: u32| !(under(backing, src) && plen > src.len() && made >= below);
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id) { return on(&a.source, a.below); }
    SELF_BINDS.lock().iter().find(|m| m.2 == id).map_or(true, |m| on(&m.0, m.3))
}

/// Is backing path `backing`, reached through the ns-0 mount `id`, the place where that is mounted?
pub fn is_root(id: u32, backing: &[u8]) -> bool {
    is_gen(id) && (ALIASES.lock().iter().any(|a| a.gen == id && a.source == backing) || SELF_BINDS.lock().iter().any(|m| m.2 == id && m.0 == backing))
}

/// [`holds`] for a file that is open: `opened` is the backing path that was asked for, `landed` where the open got to. A
/// symbolic link may have led out of the mount.
pub fn holds_landed(id: u32, opened: &[u8], landed: &[u8]) -> bool {
    if landed != opened {
        let out = |src: &[u8]| !under(landed, src);
        let left = ALIASES.lock().iter().find(|a| a.gen == id).map(|a| out(&a.source))
            .or_else(|| SELF_BINDS.lock().iter().find(|m| m.2 == id).map(|m| out(&m.0)));
        if left == Some(true) { return false; }
    }
    holds(id, landed)
}

/// The mount at exactly `mountpoint` shows the mounts below its source as they are, with their own flags: made with
/// MS_REC, or one of the kernel's own trees on its own place (/dev, with /dev/shm in it).
pub fn set_recursive(mountpoint: &[u8]) {
    if let Some(a) = ALIASES.lock().iter_mut().find(|a| a.mountpoint == mountpoint) { a.below = 0; }
    else if let Some(m) = SELF_BINDS.lock().iter_mut().find(|m| m.0.as_slice() == mountpoint) { m.3 = 0; }
    fscore::vfast::bump();
}

/// The namespace path of backing path `backing` in the mount `id`, for a task with root `root`: None when the mount is
/// gone, outside that root, or when the path leads to another place by now (something is mounted over it).
pub fn name_in(id: u32, backing: &[u8], root: Option<&[u8]>) -> Option<Vec<u8>> {
    let name = mount_name(id, backing)?;
    if !under(&name, root.unwrap_or(b"/")) || mount_at(&name)?.0 != id { return None; }
    if translate(&name).as_deref().unwrap_or(&name) == backing { Some(name) } else { None }
}

/// The name that the backing path `backing` has below the mount point of `id`, whatever that name leads to now.
pub fn mount_name(id: u32, backing: &[u8]) -> Option<Vec<u8>> {
    let alias = ALIASES.lock().iter().find(|a| a.gen == id && under(backing, &a.source)).map(|a| rebase(backing, &a.source, &a.mountpoint));
    alias.or_else(|| SELF_BINDS.lock().iter().find(|m| m.2 == id && under(backing, &m.0)).map(|_| backing.to_vec())) // bounded: PATH_MAX, and None says that the mount is gone
}

/// fspick in namespace 0: `(fstype, flags)` of the alias/bind mount at exactly `path`.
pub fn mount_info(path: &[u8]) -> Option<(&'static str, u8)> {
    ALIASES.lock().iter().find(|a| a.mountpoint == path).map(|a| (a.fstype, a.flags & ENFORCED))
}

/// Is the mount `id` a bind mount, and not one that a file system got when it was mounted?
pub fn is_bind(id: u32) -> bool { !ALIASES.lock().iter().any(|a| a.gen == id && a.fstype != "none") }

/// The mount point of the ns-0 mount with identity `id` when it shows just `source`.
pub fn mountpoint_of(id: u32, source: &[u8]) -> Option<Vec<u8>> {
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id && a.source == source) { return Some(a.mountpoint.clone()); }
    SELF_BINDS.lock().iter().find(|m| m.2 == id && m.0 == source).map(|m| m.0.clone())
}

/// Flags of the ns-0 mount with identity `id`: the live ones, or those it had when it was removed. None: not known.
pub fn flags_by_id(id: u32) -> Option<u8> {
    for a in ALIASES.lock().iter() { if a.gen == id { return Some(a.kept()); } }
    for m in SELF_BINDS.lock().iter() { if m.2 == id { return Some(m.1 & CARRIED); } }
    MREFS.lock().get(id).and_then(|d| d.1.as_ref().map(|g| g.0))
}

/// Is the ns-0 mount `id` mounted (not only remembered by the files opened through it)?
pub fn is_live(id: u32) -> bool { ALIASES.lock().iter().any(|a| a.gen == id) || SELF_BINDS.lock().iter().any(|m| m.2 == id) }

/// What the alias mount with identity `id` shows (its backing path).
pub fn source_by_id(id: u32) -> Option<Vec<u8>> {
    ALIASES.lock().iter().find(|a| a.gen == id).map(|a| a.source.to_vec())
}

/// May a set-ID program run from the ns-0 mount with identity `id` (an alias mount made to honour them, or a self bind)?
/// Not once the mount is gone.
pub fn suid_by_id(id: u32) -> bool {
    ALIASES.lock().iter().any(|a| a.gen == id && a.suid) || SELF_BINDS.lock().iter().any(|m| m.2 == id)
}

/// Set or clear only the read-only flag of the mount with generation `id`.
pub fn set_ro(id: u32, ro: bool) {
    let f = |fl: &mut u8| if ro { *fl |= super::MNT_RDONLY } else { *fl &= !super::MNT_RDONLY };
    if let Some(a) = ALIASES.lock().iter_mut().find(|a| a.gen == id) { f(&mut a.flags); }
    else if let Some(m) = SELF_BINDS.lock().iter_mut().find(|m| m.2 == id) { f(&mut m.1); }
    fscore::vfast::bump();
    recount();
}

/// Replace the flags of the mount at exactly `mountpoint`. False when none is.
pub fn set_flags(mountpoint: &[u8], flags: u8) -> bool { id_at(mountpoint).is_some_and(|id| set_flags_of(id, flags)) }
/// [`set_flags`] of the mount `id`, whatever its name is now.
pub fn set_flags_of(id: u32, flags: u8) -> bool {
    let mut hit = false;
    if let Some(a) = ALIASES.lock().iter_mut().find(|a| a.gen == id) {
        a.flags = flags & !super::MNT_NOSUID;
        if flags & super::MNT_NOSUID != 0 { a.suid = false; }
        hit = true;
    }
    else if let Some(m) = SELF_BINDS.lock().iter_mut().find(|m| m.2 == id) { m.1 = flags; hit = true; }
    changed();
    recount();
    hit
}

/// Prefix of the synthetic source of a bind mount whose source is an nsfs
/// file: `/.leandros-ns/<link kind>/<namespace id>`. The alias holds one
/// reference on that namespace for as long as it is mounted.
pub const NS_SRC: &[u8] = b"/.leandros-ns/";

/// `(link kind, namespace id)` when `p` names a bound namespace.
pub fn ns_src(p: &[u8]) -> Option<(u8, u16)> {
    let r = p.strip_prefix(NS_SRC)?;
    let sl = r.iter().position(|&c| c == b'/')?;
    let k: u8 = core::str::from_utf8(&r[..sl]).ok()?.parse().ok()?;
    let id: u16 = core::str::from_utf8(&r[sl + 1..]).ok()?.parse().ok()?;
    Some((k, id))
}

/// Mount points made by self-binds (for `ns0_mountpoints`).
pub fn self_binds() -> Result<Vec<(Vec<u8>, u64)>, i32> { copy_of(&SELF_BINDS, |m| Ok((copy(&m.0)?, m.4))) }
/// `f` of every entry of a table, whose copy is allocated without the lock.
fn copy_of<T, R>(t: &Mutex<Vec<T>>, f: impl Fn(&T) -> Result<R, i32>) -> Result<Vec<R>, i32> { some_of(t, |_| true, f) }
/// The same of the entries that `pick` takes: no memory is asked for when there are none.
fn some_of<T, R>(t: &Mutex<Vec<T>>, pick: impl Fn(&T) -> bool, f: impl Fn(&T) -> Result<R, i32>) -> Result<Vec<R>, i32> {
    let mut v = Vec::new();
    loop {
        let g = t.lock();
        let want = g.iter().filter(|e| pick(e)).count();
        if v.capacity() >= want {
            for e in g.iter().filter(|e| pick(e)) { push(&mut v, f(e)?)?; }
            return Ok(v);
        }
        drop(g);
        v = grown(want)?;
    }
}
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// `p` equals `prefix` or lies below it (component boundary respected).
pub fn under(p: &[u8], prefix: &[u8]) -> bool {
    if prefix == b"/" { return p.first() == Some(&b'/'); }
    p.starts_with(prefix) && (p.len() == prefix.len() || p[prefix.len()] == b'/')
}

/// `prefix` + the part of `p` below `old` (which `p` must be `under`).
fn rebase(p: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let rest = if old == b"/" { &p[..] } else { &p[old.len()..] };
    let mut v = Vec::with_capacity(new.len() + rest.len());
    if new == b"/" {
        if rest.is_empty() { v.push(b'/'); } else { v.extend_from_slice(rest); }
    } else {
        v.extend_from_slice(new);
        v.extend_from_slice(rest);
    }
    v
}

/// Add (or replace) the alias at `mountpoint`. A mount point equal to its
/// source is a no-op (mounting proc on the real /proc). EINVAL for an
/// alias whose source lies under its own mount point (a loop); ENOSPC when
/// the table is full; ENOMEM when it cannot grow. On an error nothing changed.
pub fn add(mountpoint: &[u8], source: &[u8], fstype: &'static str, device: &[u8]) -> Result<(), i32> {
    let (below, id) = (crate::next_mount_id(), next_id());
    if mountpoint == source {
        // A self-bind (`mount --bind /run/netns /run/netns`): the path stays
        // as it is, but becomes a mount point so its propagation can change.
        let mp = copy(mountpoint)?;
        let mut sb = lock_room(&SELF_BINDS, 1)?;
        if !sb.iter().any(|m| m.0.as_slice() == mountpoint) {
            if sb.len() >= MAX_ALIASES { return Err(-28); }
            NAMES.add(mountpoint);
            sb.push((mp, 0, id, below, made_now()));
            SELF_N.store(sb.len(), Ordering::Release); changed();
        }
        return Ok(());
    }
    if under(source, mountpoint) { return Err(-22); }
    let (mp, mut src, mut dev) = (copy(mountpoint)?, copy(source)?, copy(device)?);
    let on = if crate::covers() { None } else { Some(stand(mountpoint)) };
    let mut t = lock_room(&ALIASES, 1)?;
    if let Some(a) = t.iter_mut().find(|a| a.mountpoint == mountpoint) {
        // One entry for each place: this one would be lost with what is on it.
        if is_further(a) { return Err(-16); }
        let old_dp = own_inst(&a.source);
        let old = tmpfs_inst_of(&a.source);
        if let Some((_, id)) = ns_src(&a.source) { crate::sched_ns_put(id); }
        detach(a.gen, a.kept(), &a.source);
        core::mem::swap(&mut a.source, &mut src);
        a.fstype = fstype;
        core::mem::swap(&mut a.device, &mut dev);
        (a.gen, a.made) = (id, made_now());
        a.flags = 0;
        a.suid = false;
        a.below = below;
        changed();
        if let Some(n) = tmpfs_inst_of(source) { super::sb_get(n); }
        if let Some(n) = own_inst(source) { super::sb_get(n); }
        drop(t);
        if let Some(n) = old { super::sb_put(n); }
        if let Some(n) = old_dp { super::sb_put(n); }
        if let Some(on) = on { crate::note_cover_ns0(&on); }
        crate::inotify::mounted_over(mountpoint);
        return Ok(());
    }
    if t.len() >= MAX_ALIASES { return Err(-28); }
    NAMES.add(mountpoint);
    t.push(Alias { mountpoint: mp, source: src, fstype, device: dev, flags: 0, gen: id, made: made_now(), suid: false, below });
    ACTIVE.store(t.len(), Ordering::Release); changed();
    // A mount holds a reference on the tmpfs instance it exposes.
    if let Some(n) = tmpfs_inst_of(source) { super::sb_get(n); }
    if let Some(n) = own_inst(source) { super::sb_get(n); }
    drop(t);
    if let Some(on) = on { crate::note_cover_ns0(&on); }
    crate::inotify::mounted_over(mountpoint);
    Ok(())
}

/// Does the alias at exactly `mountpoint` show `source` as a mount of the type `fstype`?
pub fn shows(mountpoint: &[u8], source: &[u8], fstype: &str) -> bool {
    ACTIVE.load(Ordering::Acquire) != 0 && ALIASES.lock().iter().any(|a| a.mountpoint == mountpoint && a.source == source && a.fstype == fstype)
}

/// The superblock id when `p` names a devpts instance, or names or lies below the queues of an IPC namespace.
fn own_inst(p: &[u8]) -> Option<u32> { crate::devpts::inst_of_backing(p).or_else(|| crate::mqueue::inst_of(p)).or_else(|| overlay_inst_of(p)) }

/// The superblock id when `p` names or lies below an overlay's own root `/.leandros-sb/overlay/<id>`.
pub fn overlay_inst_of(p: &[u8]) -> Option<u32> { inst_below(p, b"/.leandros-sb/overlay/") }
fn inst_below(p: &[u8], dir: &[u8]) -> Option<u32> {
    let r = p.strip_prefix(dir)?;
    let end = r.iter().position(|&c| c == b'/').unwrap_or(r.len());
    core::str::from_utf8(&r[..end]).ok()?.parse().ok()
}
/// [`tmpfs_sb_at`] for an overlay with a root of its own.
pub fn overlay_sb_at(mountpoint: &[u8]) -> Option<(u32, u32)> {
    let sb = { let t = ALIASES.lock(); t.iter().find(|a| a.mountpoint == mountpoint).and_then(|a| overlay_inst_of(&a.source))? };
    Some((sb, super::sb_refs(sb)?))
}

/// The superblock id when `p` names (or lies below) a tmpfs instance root
/// `/.leandros-sb/tmpfs/<id>`.
pub fn tmpfs_inst_of(p: &[u8]) -> Option<u32> { inst_below(p, b"/.leandros-sb/tmpfs/") }

/// The tmpfs instance exposed by the alias mounted exactly at `mountpoint`, with its reference count
/// (1 = this is the instance's last mount).
pub fn tmpfs_sb_at(mountpoint: &[u8]) -> Option<(u32, u32)> {
    let sb = { let t = ALIASES.lock(); t.iter().find(|a| a.mountpoint == mountpoint).and_then(|a| tmpfs_inst_of(&a.source))? };
    Some((sb, super::sb_refs(sb)?))
}

/// Is `p` hidden by an alias mounted on it or on a directory above it?
pub fn covered(p: &[u8]) -> bool {
    ACTIVE.load(Ordering::Acquire) != 0 && ALIASES.lock().iter().any(|a| under(p, &a.mountpoint))
}

/// Mount points of the aliases that are further mounts of the f2fs volume of `device` (lane f2fsdblmnt2).
/// (Another volume may stand on the same name.)
pub fn f2fs_mounts_of(device: &[u8]) -> Long<Vec<u8>> {
    gather(|| ALIASES.lock(), |t| t.iter().filter(|a| is_f2fs_of(a, device)).count(),
        |t, l| for a in t.iter().filter(|a| is_f2fs_of(a, device)) { l.push(a.mountpoint.clone()); })
}
fn is_f2fs_of(a: &Alias, device: &[u8]) -> bool { is_further(a) && a.device == device }
/// Is `a` a further mount of a volume? Its source is a door then; a bind mount may be given the name of any type.
fn is_further(a: &Alias) -> bool { is_volume(a.fstype) && super::is_door(&a.source) && !crate::is_own_door(&a.source) }
/// The types whose volume can have further mounts. (What is said of f2fs here holds for all of them.)
pub fn is_volume(fstype: &str) -> bool { matches!(fstype, "f2fs" | "xfs" | "vfat" | "exfat" | "ext4" | "ext3" | "ext2") }
/// Is there one at all?
pub fn any_f2fs_mount_of(device: &[u8]) -> bool { ALIASES.lock().iter().any(|a| is_f2fs_of(a, device)) }

/// The door (`crate::open_door`) and the device of the f2fs instance an alias mounted exactly at `mountpoint` shows.
pub fn f2fs_source_at(mountpoint: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    ALIASES.lock().iter().find(|a| is_further(a) && a.mountpoint == mountpoint).map(|a| (a.source.clone(), a.device.clone()))
}

/// The device of the f2fs instance that the alias `id` shows.
pub fn f2fs_device_of(id: u32) -> Option<Vec<u8>> { ALIASES.lock().iter().find(|a| a.gen == id && is_further(a)).map(|a| a.device.clone()) }

/// Open file descriptions opened through the alias with generation `gen`.
pub fn open_refs(gen: u32) -> usize { MREFS.lock().get(gen).map_or(0, |d| d.0 as usize) }

/// The generation of the alias or self-bind mounted exactly at `mountpoint` (the one `remove` takes away).
pub fn id_at(mountpoint: &[u8]) -> Option<u32> {
    let own = SELF_BINDS.lock().iter().find(|m| m.0.as_slice() == mountpoint).map(|m| m.2);
    own.or_else(|| ALIASES.lock().iter().find(|a| a.mountpoint == mountpoint).map(|a| a.gen))
}

/// File systems mounted on top of an alias or bind mount, `(id of the alias, MountEntry::made)`. The table of file systems has
/// them under the source's path, where the name of the mount point leads; which of the two mounts is on top it cannot tell.
static OVER: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
/// The length of `OVER`, for a look without the lock.
static OVER_N: AtomicUsize = AtomicUsize::new(0);
/// Take the entries out of `OVER` that `keep` does not want.
fn over_keep(keep: impl Fn(&(u32, u64)) -> bool) { let mut t = OVER.lock(); t.retain(keep); OVER_N.store(t.len(), Ordering::Release); }

/// The place in `OVER` for a file system that is about to be mounted on the mount `id`. Taken before that, because a mount that is
/// made cannot fail for want of memory. Dropped without [`Over::made`], it is free again.
#[must_use]
pub struct Over { id: u32, made: u64 }
/// `made` of a place whose file system is not mounted yet: this and a number.
const OVER_NOT_YET: u64 = 1 << 63;
/// Take a place for [`Over::made`]. The mounts that are gone make room.
pub fn over(id: u32) -> Result<Over, i32> {
    static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let mut i = 0;
    while let Some(e) = { let t = OVER.lock(); t.get(i).copied() } {
        if e.1 & OVER_NOT_YET != 0 || is_live(e.0) && crate::mounts().any(|m| m.made == e.1) { i += 1; continue; }
        over_keep(|x| *x != e);
    }
    let o = Over { id, made: OVER_NOT_YET | NEXT.fetch_add(1, Ordering::Relaxed) };
    { let mut t = lock_room(&OVER, 1)?; t.push((o.id, o.made)); OVER_N.store(t.len(), Ordering::Release); }
    Ok(o)
}
impl Over {
    /// The file system mounted at time `made` stands on the mount.
    pub fn made(self, made: u64) {
        let mut t = OVER.lock();
        if let Some(e) = t.iter_mut().find(|e| **e == (self.id, self.made)) { e.1 = made; }
        changed(); // under the lock: see `remove_at`
        drop(t); // the drop of `self` takes the lock
    }
}
impl Drop for Over { fn drop(&mut self) { over_keep(|e| *e != (self.id, self.made)); } }
/// Does the file system mounted at time `made` stand on the alias or bind mount `id`? None: nothing does.
pub fn stands_on(id: u32, made: Option<u64>) -> bool {
    OVER_N.load(Ordering::Acquire) != 0 && OVER.lock().iter().any(|e| e.0 == id && made.is_none_or(|m| e.1 == m))
}
/// Is a file system just being mounted on the mount `id`?
fn over_soon(id: u32) -> bool { OVER_N.load(Ordering::SeqCst) != 0 && OVER.lock().iter().any(|e| e.0 == id && e.1 & OVER_NOT_YET != 0) }
/// The alias mount that the name `path` leads through, or 0.
pub fn way(path: &[u8]) -> u32 {
    if ACTIVE.load(Ordering::Acquire) == 0 { return 0; }
    ALIASES.lock().iter().filter(|a| under(path, &a.mountpoint)).max_by_key(|a| a.mountpoint.len()).map_or(0, |a| a.gen)
}
/// The alias or bind mount that a file system mounted at the name `path` stands on: the one of that name, or the one whose place
/// another mount shows there.
pub fn ground_of(path: &[u8]) -> Option<u32> { id_at(path).or_else(|| root_named(path)) }
/// Does the file system mounted at time `made` stand on the alias or bind mount that the name `path` leads to?
pub fn is_over(path: &[u8], made: u64) -> bool { ground_of(path).is_some_and(|id| OVER.lock().contains(&(id, made))) }

/// The generations of the further mounts of the f2fs volume of `device`.
pub fn f2fs_ids_of(device: &[u8]) -> Vec<u32> {
    ALIASES.lock().iter().filter(|a| is_f2fs_of(a, device)).map(|a| a.gen).collect()
}

/// The f2fs volume of `device` went read-only or read-write: its further mounts say the same.
pub fn set_f2fs_rdonly(device: &[u8], ro: bool) {
    let mut hit = false;
    for a in ALIASES.lock().iter_mut().filter(|a| is_f2fs_of(a, device)) {
        a.flags = if ro { a.flags | super::MNT_RDONLY } else { a.flags & !super::MNT_RDONLY };
        hit = true;
    }
    if hit { fscore::vfast::bump(); recount(); }
}

/// Does a mount, or a file opened through one that is gone, lie behind `door` ([`crate::open_door`])?
pub fn door_used(door: &[u8]) -> bool {
    ALIASES.lock().iter().any(|a| under(&a.source, door)) || MREFS.lock().values().any(|d| d.1.as_ref().is_some_and(|l| under(&l.1, door)))
}

/// Does some alias mount point (any kind) lie below `prefix`? (Mounts nested inside a volume.)
pub fn any_mountpoint_below(prefix: &[u8]) -> bool {
    ALIASES.lock().iter().any(|a| a.mountpoint != prefix && under(&a.mountpoint, prefix))
        || SELF_BINDS.lock().iter().any(|m| m.0.as_slice() != prefix && under(&m.0, prefix))
}

/// The alias and bind mounts made at a name below `mp`, that of the mount made at time `since`, after it: (mount point, id), deepest
/// first. (An older one is covered by it.) An umount asks this: it must not need memory for the mounts that lie elsewhere.
pub fn mounts_below(since: u64, mp: &[u8]) -> Result<Vec<(Vec<u8>, u32)>, i32> {
    let hit = |p: &[u8], made: u64| made > since && p != mp && under(p, mp);
    let mut all = some_of(&ALIASES, |a| hit(&a.mountpoint, a.made), |a| Ok((copy(&a.mountpoint)?, a.gen)))?;
    for m in some_of(&SELF_BINDS, |m| hit(&m.0, m.4), |m| Ok((copy(&m.0)?, m.2)))? { push(&mut all, m)?; }
    all.sort_unstable_by_key(|m| core::cmp::Reverse(m.0.len()));
    Ok(all)
}
/// A file system was mounted by a name that leads through an alias mount: an umount of that one which has not seen it looks again.
pub fn mounted_through() { changed(); }

/// The instance of `device` served at prefix `old` leaves it (its primary mount is being unmounted while the f2fs alias mounted at `mp`
/// keeps it alive): the alias at `mp` becomes the instance's place, `new` = the backing path of the directory `mp` stands on.
/// `f(new, flags, suid)` moves the mount registration (`flags`/`suid`: the alias's own); it runs with the alias table locked, so no path translates between the
/// move and the retargeting of every other alias that showed `old`. False (nothing changed) when no such alias is left
/// (it was unmounted meanwhile), `new` would lie inside the volume itself, or `f` refuses.
pub fn promote(old: &[u8], device: &[u8], mp: &[u8], f: impl FnOnce(&[u8], u8, bool) -> bool) -> bool {
    let mut t = ALIASES.lock();
    let Some(idx) = t.iter().position(|a| a.mountpoint == mp && is_f2fs_of(a, device)) else { return false };
    if crate::door_in_use(&t[idx].source) { return false; }
    // The directory the alias covers: `mp` translated through every OTHER alias.
    let mut cur: Vec<u8> = mp.to_vec();
    for _ in 0..8 {
        let best = t.iter().enumerate().filter(|(i, a)| *i != idx && under(&cur, &a.mountpoint)).max_by_key(|(_, a)| a.mountpoint.len());
        match best {
            Some((_, a)) => cur = rebase(&cur, &a.mountpoint, &a.source),
            None => break,
        }
    }
    // Neither place may contain the other: a path under both would be ambiguous while ops routed before the move drain.
    if super::is_door_path(&cur) && crate::door_port(&cur) == crate::door_port(&t[idx].source) { return false; }
    if under(&cur, old) || under(old, &cur) || !f(&cur, t[idx].flags, t[idx].suid) { return false; }
    let gone = t.remove(idx);
    NAMES.remove(&gone.mountpoint);
    detach(gone.gen, gone.kept(), old);
    // Another volume under the same name stays there, and so do its other mounts.
    for a in t.iter_mut() { if under(&a.source, old) && (!is_further(a) || a.device == device) { a.source = rebase(&a.source, old, &cur); } }
    for g in MREFS.lock().values_mut().filter_map(|d| d.1.as_mut()) { if under(&g.1, old) { g.1 = rebase(&g.1, old, &cur); } }
    // Nothing else goes by the door of the mount that took over: it closes. (Paths translated before this still do: the routing table
    // leads them to the volume, see `Snapshot::closed_door`.)
    let door = &gone.source;
    for a in t.iter_mut() { if under(&a.source, door) { a.source = rebase(&a.source, door, &cur); } }
    for g in MREFS.lock().values_mut().filter_map(|d| d.1.as_mut()) { if under(&g.1, door) { g.1 = rebase(&g.1, door, &cur); } }
    ACTIVE.store(t.len(), Ordering::Release); changed();
    drop(t);
    recount();
    crate::close_door(&gone.source);
    true
}

/// Remove the alias mounted exactly at `mountpoint`. False when none is.
pub fn remove(mountpoint: &[u8]) -> bool { remove_at(mountpoint, None) == Some(Ok(true)) }
/// The same, but only while [`gen`] is `at`, so that the mount goes away which the caller has looked at by this name. None: the
/// tables have changed since (a rename may have moved the mount), and nothing is done. EBUSY, with `at`: a file system is just
/// being mounted on it.
pub fn remove_at(mountpoint: &[u8], at: Option<u64>) -> Option<Result<bool, i32>> {
    let stale = || at.is_some_and(|at| gen() != at);
    // Asked with the table locked: a mount that takes its place later sees that this one is gone. Then `stale` again, since the
    // mount may have been completed in between.
    let soon = |id: u32| at.is_some() && over_soon(id);
    {
        let mut sb = SELF_BINDS.lock();
        if stale() { return None; }
        if let Some(i) = sb.iter().position(|m| m.0.as_slice() == mountpoint) {
            if soon(sb[i].2) { return Some(Err(-16)); }
            if stale() { return None; }
            let m = sb.remove(i); NAMES.remove(&m.0); SELF_N.store(sb.len(), Ordering::Release); changed(); drop(sb); detach(m.2, m.1, &m.0); recount(); return Some(Ok(true)); }
    }
    let mut t = ALIASES.lock();
    if stale() { return None; }
    if t.iter().find(|a| a.mountpoint == mountpoint).is_some_and(|a| soon(a.gen)) { return Some(Err(-16)); }
    if stale() { return None; }
    let nsid = t.iter().find(|a| a.mountpoint == mountpoint).and_then(|a| ns_src(&a.source));
    let before = t.len();
    let gone = t.iter().find(|a| a.mountpoint == mountpoint).and_then(|a| own_inst(&a.source));
    let tmp_inst = t.iter().find(|a| a.mountpoint == mountpoint).and_then(|a| tmpfs_inst_of(&a.source));
    if let Some(a) = t.iter().find(|a| a.mountpoint == mountpoint) { NAMES.remove(mountpoint); detach(a.gen, a.kept(), &a.source); }
    t.retain(|a| a.mountpoint != mountpoint);
    let removed = t.len() != before;
    ACTIVE.store(t.len(), Ordering::Release);
    // (Nothing removed is no change: `at` of another caller stays good.)
    if removed { changed(); } else { fscore::vfast::bump(); }
    drop(t);
    recount();
    // A devpts or mqueue superblock lives as long as its last mount (copies hold refs).
    if let Some(id) = gone { super::sb_put(id); }
    // The last mount of a tmpfs instance frees it.
    if let Some(n) = tmp_inst { super::sb_put(n); }
    crate::reap_doors();
    if removed { if let Some((_, id)) = nsid { crate::sched_ns_put(id); } }
    Some(Ok(removed))
}

/// Rewrite a namespace path to the backing path the VFS serves, following
/// the longest matching mount point (repeatedly, so an alias whose source is
/// itself under another alias still lands). `None` when no alias applies —
/// the overwhelmingly common case, answered without taking the lock.
pub fn translate(path: &[u8]) -> Option<Vec<u8>> {
    if ACTIVE.load(Ordering::Acquire) == 0 { return None; }
    let t = ALIASES.lock();
    let mut cur: Option<Vec<u8>> = None;
    for _ in 0..8 {
        let p: &[u8] = cur.as_deref().unwrap_or(path);
        let best = t.iter()
            .filter(|a| under(p, &a.mountpoint))
            .max_by_key(|a| a.mountpoint.len());
        match best {
            Some(a) => cur = Some(rebase(p, &a.mountpoint, &a.source)),
            None => break,
        }
    }
    cur
}

/// The alias mount whose root the name `path` leads to: its own name, or one below another mount that shows its place.
pub fn root_named(path: &[u8]) -> Option<u32> {
    if ACTIVE.load(Ordering::Acquire) == 0 { return None; }
    let t = ALIASES.lock();
    let (mut cur, mut at): (Option<Vec<u8>>, _) = (None, None);
    for _ in 0..8 {
        let p: &[u8] = cur.as_deref().unwrap_or(path);
        let Some(a) = t.iter().filter(|a| under(p, &a.mountpoint)).max_by_key(|a| a.mountpoint.len()) else { break };
        // (What it shows may lie in another alias mount again.)
        at = at.or((p == &a.mountpoint[..]).then_some(a.gen));
        cur = Some(rebase(p, &a.mountpoint, &a.source)); // bounded: PATH_MAX
    }
    at
}

/// [`translate`] and the id of the alias mount [`mount_at`] reports, in one pass over the table (open's fast path).
/// `None`: a self bind covers the path or the mount carries enforced flags (read-only, nodev ...): the caller takes the general
/// path. `Some((None, None))`: nothing mounted at the path.
pub fn translate_plain(path: &[u8]) -> Option<(Option<Vec<u8>>, Option<u32>)> {
    // A self bind covering the path decides the mount id (and its flags): the general path.
    if SELF_N.load(Ordering::Acquire) != 0 && SELF_BINDS.lock().iter().any(|m| under(path, &m.0)) { return None; }
    if ACTIVE.load(Ordering::Acquire) == 0 { return Some((None, None)); }
    let t = ALIASES.lock();
    let id = match t.iter().filter(|a| under(path, &a.mountpoint)).max_by_key(|a| a.mountpoint.len()) {
        Some(a) => { if a.flags & CARRIED != 0 || stands_on(a.gen, None) { return None; } Some(a.gen) }
        None => None,
    };
    let mut cur: Option<Vec<u8>> = None;
    for _ in 0..8 {
        let p: &[u8] = cur.as_deref().unwrap_or(path);
        match t.iter().filter(|a| under(p, &a.mountpoint)).max_by_key(|a| a.mountpoint.len()) {
            Some(a) => cur = Some(rebase(p, &a.mountpoint, &a.source)),
            None => break,
        }
    }
    drop(t);
    // A mount below the alias is not the alias's: nothing to record.
    let id = id.filter(|&i| holds(i, cur.as_deref().unwrap_or(path)));
    Some((cur, id))
}

/// The inverse of [`translate`] as seen by a task whose root is `root`
/// (`None` = not chrooted): a backing path that is not itself visible under
/// `root` but lies under the source of an alias mounted inside `root` is
/// reported at that mount point. Returns `None` when nothing applies.
pub fn reverse(path: &[u8], root: Option<&[u8]>) -> Option<Vec<u8>> {
    if ACTIVE.load(Ordering::Acquire) == 0 { return None; }
    let root = root.unwrap_or(b"/");
    // A hidden superblock path (a tmpfs/devpts/... instance behind a mount) is never visible as such: with no
    // chroot every path is "under /", yet only its mount point names it (dirfd bases of `*at` calls: fd -> path).
    if under(path, root) && !under(path, crate::mnt::SB_ROOT) { return None; }
    let t = ALIASES.lock();
    t.iter()
        .filter(|a| under(path, &a.source) && under(&a.mountpoint, root))
        .max_by_key(|a| a.source.len())
        .map(|a| rebase(path, &a.source, &a.mountpoint))
}

/// The name of the hidden path `path` below the mount of a superblock that shows it, the mount `id` if that one does. None for the root
/// of a superblock: its mounts are listed themselves.
pub fn shown_below(path: &[u8], id: u32) -> Option<Vec<u8>> {
    let t = ALIASES.lock();
    t.iter().filter(|a| crate::mnt::is_sb_path(&a.source) && path.len() > a.source.len() && under(path, &a.source))
        .max_by_key(|a| (a.gen == id, a.source.len()))
        .map(|a| rebase(path, &a.source, &a.mountpoint))
}

/// Does namespace path `path` lie under some alias mount point, or a self bind made nosuid? Every alias
/// mount but a tmpfs or overlay instance or a further mount of an f2fs volume is nosuid: they put the kernel's own trees (/proc, /dev, /sys) and
/// bind-mounted host directories (/tmp, /home) into chroot jails, and no
/// set-ID program should gain privileges from a path that only exists to
/// make a jail work. /proc/mounts lists them `nosuid`.
pub fn crosses(path: &[u8]) -> bool {
    if SELF_N.load(Ordering::Acquire) != 0
        && SELF_BINDS.lock().iter().any(|m| m.1 & super::MNT_NOSUID != 0 && under(path, &m.0)) { return true; }
    if ACTIVE.load(Ordering::Acquire) == 0 { return false; }
    ALIASES.lock().iter().any(|a| !a.suid && under(path, &a.mountpoint))
}

/// The alias at exactly `mountpoint` honours set-ID bits (see [`Alias::suid`]).
pub fn set_suid(mountpoint: &[u8], suid: bool) -> bool {
    let mut hit = false;
    if let Some(a) = ALIASES.lock().iter_mut().find(|a| a.mountpoint == mountpoint) { a.suid = suid; hit = true; }
    changed();
    hit
}

/// [`set_suid`] of the mount `id`.
pub fn set_suid_of(id: u32, suid: bool) {
    if let Some(a) = ALIASES.lock().iter_mut().find(|a| a.gen == id) { a.suid = suid; }
    changed();
}

/// Is the alias mounted exactly at `mountpoint` one that honours set-ID bits?
pub fn suid_at(mountpoint: &[u8]) -> bool {
    ALIASES.lock().iter().any(|a| a.mountpoint == mountpoint && a.suid)
}

/// Do set-ID bits count on the mount `id` of this namespace? Not on one that is gone.
pub fn honours_suid(id: u32) -> bool {
    if let Some(a) = ALIASES.lock().iter().find(|a| a.gen == id) { return a.suid && a.flags & super::MNT_NOSUID == 0; }
    SELF_BINDS.lock().iter().find(|m| m.2 == id).map_or(false, |m| m.1 & super::MNT_NOSUID == 0)
}

/// Has the mount `id` a nosuid of its own? A tmpfs or overlay instance and a further mount of an f2fs volume; every other alias is nosuid.
pub fn has_suid_flag(id: u32) -> bool {
    ALIASES.lock().iter().any(|a| a.gen == id && match a.fstype {
        "tmpfs" => tmpfs_inst_of(&a.source).is_some(),
        "overlay" => overlay_inst_of(&a.source).is_some(),
        _ => is_further(a),
    })
}

/// Is `id` a further mount of an f2fs volume or an overlay with a root of its own, and do set-ID bits count on it?
pub fn suid_volume(id: u32) -> bool {
    ALIASES.lock().iter().any(|a| a.gen == id && (a.fstype == "overlay" || is_further(a)) && a.suid && a.flags & super::MNT_NOSUID == 0)
}

/// Is the mount `id` a tmpfs that is always nosuid ([`crate::tmpfs_always_nosuid`])?
pub fn always_nosuid(id: u32) -> bool {
    ALIASES.lock().iter().any(|a| a.gen == id && a.fstype == "tmpfs" && crate::tmpfs_always_nosuid(&a.mountpoint))
}

/// The mount point of the alias whose mount point is exactly `path`.
pub fn is_mountpoint(path: &[u8]) -> bool {
    if ACTIVE.load(Ordering::Acquire) == 0 { return SELF_BINDS.lock().iter().any(|m| m.0.as_slice() == path); }
    ALIASES.lock().iter().any(|a| a.mountpoint == path) || SELF_BINDS.lock().iter().any(|m| m.0.as_slice() == path)
}

/// Snapshot `(mountpoint, source, fstype, device)` of every alias.
pub fn entries() -> Result<Vec<(Vec<u8>, Vec<u8>, &'static str, Vec<u8>, u64)>, i32> {
    if ACTIVE.load(Ordering::Acquire) == 0 { return Ok(Vec::new()); }
    copy_of(&ALIASES, |a| Ok((copy(&a.mountpoint)?, copy(&a.source)?, a.fstype, copy(&a.device)?, a.made)))
}

/// One alias or self-bind mount, for /proc/mounts.
pub struct Row { pub device: Vec<u8>, pub mountpoint: Vec<u8>, pub fstype: &'static str, pub sb: Option<u32>,
    /** The `st_dev` of what is mounted. */ pub dev: Option<u64> }

/// `f` for every alias, then every self-bind, that is mounted now and still is when its turn comes. No lock is held in `f`, and
/// memory is only taken while no lock is held: the ids first, then one mount at a time. False: no memory.
pub fn each(f: &mut dyn FnMut(&Row)) -> bool {
    let mut row = Row { device: Vec::new(), mountpoint: Vec::new(), fstype: "none", sb: None, dev: None };
    each_of(&ALIASES, |a| a.gen, |a| (&a.device, &a.mountpoint, a.fstype, tmpfs_inst_of(&a.source).or_else(|| overlay_inst_of(&a.source)), &a.source), &mut row, f)
        && each_of(&SELF_BINDS, |m| m.2, |m| (b"none", &m.0, "none", None, &m.0), &mut row, f)
}
fn each_of<T>(tab: &Mutex<Vec<T>>, id: fn(&T) -> u32, get: for<'a> fn(&'a T) -> (&'a [u8], &'a [u8], &'static str, Option<u32>, &'a [u8]),
              row: &mut Row, f: &mut dyn FnMut(&Row)) -> bool {
    let mut ids: Vec<u32> = Vec::new();
    loop {
        let n = tab.lock().len();
        if ids.try_reserve_exact(n).is_err() { return false; }
        let t = tab.lock();
        if t.len() <= ids.capacity() { ids.extend(t.iter().map(id)); break; }
    }
    // Room for usual names, so that most are copied with one look.
    if !ids.is_empty() && (row.device.try_reserve(64).is_err() || row.mountpoint.try_reserve(64).is_err()) { return false; }
    for (i, &want) in ids.iter().enumerate() {
        loop {
            let (nd, nm);
            {
                let t = tab.lock();
                // Entries only move towards the front (removals): look from where it was.
                let Some(e) = t.iter().take(i + 1).rev().find(|e| id(e) == want) else { break };
                let (d, m, fs, sb, root) = get(e);
                if super::moves::is_out(m) { break; }
                if d.len() <= row.device.capacity() && m.len() <= row.mountpoint.capacity() {
                    row.device.clear(); row.device.extend_from_slice(d);
                    row.mountpoint.clear(); row.mountpoint.extend_from_slice(m);
                    (row.fstype, row.sb, row.dev) = (fs, sb, crate::dev_of_backing(root));
                    drop(t);
                    f(row);
                    break;
                }
                (nd, nm) = (d.len(), m.len());
            }
            row.device.clear(); row.mountpoint.clear();
            if row.device.try_reserve(nd).is_err() || row.mountpoint.try_reserve(nm).is_err() { return false; }
        }
    }
    true
}

}

#[cfg(test)]
mod tests {
    /// The threads of one shard differ in the bits that choose the chain.
    #[test]
    fn callctx_chains() {
        use mm::hmap::Key;
        let mut n = [0; 32];
        for pid in (1003..4000).step_by(super::CC_SHARDS) { n[super::Thread(pid).bits() % 32] += 1; }
        assert!(n.iter().all(|&n| n > 0 && n < 10), "{n:?}");
    }
}
