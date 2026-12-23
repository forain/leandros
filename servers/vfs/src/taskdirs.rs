//! The working and root directories of tasks when a directory at or above them is renamed.
//!
//! They are stored as paths of the task's mount namespace (sched). On Linux a task keeps the directory itself, wherever a rename
//! takes it, so the rename changes the stored paths: [`before`] finds the tasks it is about while the old names still lead there,
//! [`Dirs::renamed`] gives them the new names once the file system and the mount tables have them.
//! Nearly every rename is about none: that costs one look at a bit per name (`sched::fs_name_may`), and one at what is renamed when the bit is set.

use alloc::sync::Arc;
use alloc::vec::Vec;
use sched::ns::NsId;
use crate::{alias, mnt, mnt::moves::Pair};

struct Dir { ns: NsId, path: Arc<[u8]>, mount: u32, to: Vec<u8> }
/// The directories that a rename takes along, with the backing paths they will have.
pub struct Dirs(Vec<Dir>);

/// `p` without the symlinks on the way to its last name.
fn straight(p: &[u8]) -> Vec<u8> { mnt::moves::straight(p, b"/", false).unwrap_or_else(|| p.to_vec()) } // bounded: PATH_MAX

/// May the renamed `p` be, or lie above, the directory of a task?
#[inline]
pub fn may(p: &[u8]) -> bool { sched::fs_name_may(mnt::moves::last(p)) }

/// The task directories at or below the names of a rename that is about to run. (Without memory they stay as they are.)
pub fn before(pairs: &[Pair], exchange: bool) -> Dirs {
    let mut out = Vec::new();
    let mut seen: Vec<&[u8]> = Vec::new();
    for q in pairs {
        for p in [&q.old, &q.new].into_iter().take(1 + exchange as usize) {
            let name = mnt::moves::last(p);
            if name.is_empty() || seen.contains(&name) || !sched::fs_name_may(name) { continue; }
            seen.push(name);
            let Some(found) = sched::fs_paths_with(name) else { continue };
            if found.is_empty() { continue; }
            let real: Vec<Pair> = pairs.iter().map(|q| Pair { old: straight(&q.old), new: straight(&q.new) }).collect();
            for (ns, path) in found {
                let (at, mount) = if ns == 0 {
                    (alias::translate(&path).unwrap_or_else(|| path.to_vec()), alias::mount_at(&path).map_or(0, |m| m.0)) // bounded: PATH_MAX
                } else {
                    match mnt::translate(ns, &path) { Some(x) => (x.backing, x.mnt_id), None => continue }
                };
                let to = [(pairs, at.clone()), (&real[..], straight(&at))].into_iter()
                    .find_map(|(pairs, at)| mnt::moves::place(pairs, exchange, &at).ok().flatten());
                // Two names of the rename may both find it.
                let Some(to) = to.filter(|_| seen.len() < 2 || !out.iter().any(|d: &Dir| d.ns == ns && d.path == path)) else { continue };
                out.push(Dir { ns, path, mount, to: to.into_vec() });
            }
        }
    }
    Dirs(out)
}

impl Dirs {
    pub fn none() -> Dirs { Dirs(Vec::new()) }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    /// The rename is done. A directory that has no name in its namespace any more keeps the old one, which leads nowhere.
    pub fn renamed(self) {
        let mut names: Vec<(NsId, Arc<[u8]>, Vec<u8>)> = Vec::new();
        for d in self.0 {
            let name = if d.ns == 0 {
                alias::name_in(d.mount, &d.to, None).or_else(|| alias::reverse(&d.to, None)).or_else(|| (!mnt::is_sb_path(&d.to)).then(|| d.to.clone()))
            } else { mnt::reverse(d.ns, &d.to, d.mount) };
            if let Some(n) = name.filter(|n| n[..] != d.path[..]) { names.push((d.ns, d.path, n)); }
        }
        while let Some(ns) = names.first().map(|n| n.0) {
            let (mut here, rest): (Vec<_>, Vec<_>) = names.into_iter().partition(|n| n.0 == ns);
            here.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            sched::rebase_fs_paths(ns, &|p| here.binary_search_by(|n| n.1[..].cmp(p)).map_or_else(|_| p.to_vec(), |i| here[i].2.clone())); // bounded: PATH_MAX
            names = rest;
        }
    }
}
