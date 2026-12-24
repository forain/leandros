//! The program path of each process (`EXE_PATHS`), and what a rename or a removal of the program does to it.
extern crate alloc;
use alloc::{boxed::Box, vec::Vec};
use mm::hmap::{HMap, Node};
use spin::Mutex;

// PATH_MAX, as the kernel's path layer allows since lane chrootgaps: a deeper
// executable must not read back from /proc/self/exe cut short.
pub const EXE_PATH_MAX: usize = 4096;
/// `vfs::MntRec`.
pub type ExeMnt = (u16, u32, u8);
/// Files one [`ExeText`] can name: the program and what it is on the layers below (overlay on overlay).
pub const EXE_TEXT_FILES: usize = 3;
/// A share in "this file is running, nobody writes to it" (the VFS keeps the count, see its `exec_text_hold`). While an
/// exec loads the program it is in the thread's `Task` ([`exec_text_set`]), then in the process's `EXE_PATHS` entry: cloned
/// by fork, dropped by the next exec or the exit. `hold` and `put` are called with `EXE_PATHS` locked and where a dead task
/// is freed, so they take no lock but their own.
pub struct ExeText { slots: [u32; EXE_TEXT_FILES], hold: fn(u32), put: fn(u32) }
impl ExeText {
    const NONE: u32 = u32::MAX;
    pub fn new(hold: fn(u32), put: fn(u32)) -> ExeText { ExeText { slots: [Self::NONE; EXE_TEXT_FILES], hold, put } }
    /// Takes over one reference to `slot`. At most EXE_TEXT_FILES of them.
    pub fn add(&mut self, slot: u32) {
        match self.slots.iter_mut().find(|s| **s == Self::NONE) { Some(s) => *s = slot, None => (self.put)(slot) }
    }
    fn each(&self, f: fn(u32)) { for &s in &self.slots { if s != Self::NONE { f(s) } } }
}
impl Clone for ExeText {
    fn clone(&self) -> ExeText { self.each(self.hold); ExeText { slots: self.slots, hold: self.hold, put: self.put } }
}
impl Drop for ExeText { fn drop(&mut self) { self.each(self.put) } }

pub struct ExeRec {
    /// The path it was run by.
    pub path: Box<[u8]>,
    /// Its path after a rename, or with " (deleted)" behind it ([`moved`]).
    pub now: Option<Box<[u8]>>,
    /// The [`moved`] call that changed `now` last.
    pub moved: u64,
    /// The mount it was run from (the VFS's `MntRec`).
    pub mnt: Option<ExeMnt>,
    /// The (st_dev, st_ino) of the file, when exec knew it.
    pub id: Option<(u64, u64)>,
    /// Only for its clones and its drop: the hold on the file.
    pub _text: Option<ExeText>,
}
/// `moves`: calls of [`moved`].
pub struct ExePaths { pub map: HMap<u32, ExeRec, 256>, moves: u64 }
impl ExePaths {
    pub const fn new() -> Self { ExePaths { map: HMap::new(), moves: 0 } }
    #[inline]
    pub fn get(&self, tgid: u32) -> Option<&[u8]> {
        if tgid == 0 { return None; }
        self.map.get(tgid).map(|b| &b.path[..])
    }
}

/// `sched::exe_moved` on `table`. `window` is called after each round, with nothing locked.
pub fn moved(table: &Mutex<ExePaths>, old: &[u8], new: Option<&[u8]>, exchange: bool, window: impl Fn()) {
    // The parts of the new path of a program with path `p`.
    fn to<'a>(p: &'a [u8], old: &[u8], new: Option<&'a [u8]>) -> Option<(&'a [u8], &'a [u8])> {
        let rest = p.strip_prefix(old)?;
        match new {
            Some(n) if rest.is_empty() || rest[0] == b'/' => Some((n, rest)),
            None if rest.is_empty() => Some((p, b" (deleted)")),
            _ => None,
        }
    }
    fn both<'a>(p: &'a [u8], old: &'a [u8], new: Option<&'a [u8]>, exchange: bool) -> Option<(&'a [u8], &'a [u8])> {
        to(p, old, new).or_else(|| if exchange { to(p, new?, Some(old)) } else { None })
    }
    let find = |p: &'_ [u8], out: &mut Vec<u8>| -> Option<usize> {
        let (a, b) = both(p, old, new, exchange)?;
        let n = (a.len() + b.len()).min(EXE_PATH_MAX);
        if out.capacity() >= n { out.clear(); out.extend(a.iter().chain(b).take(n)); }
        Some(n)
    };
    let me = { let mut t = table.lock(); t.moves += 1; t.moves };
    let mut room = Vec::new();
    // The place of the search, and whether all of it since the start was in one hold of the lock.
    let (mut at, mut whole) = ((0, 0), true);
    loop {
        // Memory is taken and given back with the table unlocked, and each round goes on where the last one was.
        let mut spent = None;
        let want = {
            let mut t = table.lock();
            match t.map.next_from(&mut at, |e| e.moved != me && both(e.now.as_ref().unwrap_or(&e.path), old, new, exchange).is_some()) {
                Some((_, e)) => match find(e.now.as_ref().unwrap_or(&e.path), &mut room) {
                    Some(n) if n != 0 && room.capacity() != n => n,
                    n => {
                        if n.is_some_and(|n| n != 0) { spent = e.now.replace(core::mem::take(&mut room).into_boxed_slice()); }
                        e.moved = me;
                        at.1 += 1;
                        0
                    }
                },
                // Nobody has the old name, and no fork is under way with it ([`inherit`]).
                None if whole => return,
                // A process that was forked between two rounds may have it, in a part that was done.
                None => { (at, whole) = ((0, 0), true); continue; }
            }
        };
        whole = false;
        drop(spent);
        if want != 0 {
            room = Vec::new();
            if room.try_reserve_exact(want).is_err() || room.capacity() != want { return; }
        }
        window();
    }
}

/// The new process `child` gets the entry of `parent`. `gap` is called between the copy and the insert.
pub fn inherit(table: &Mutex<ExePaths>, parent: u32, child: u32, gap: impl Fn()) {
    // Copied on the heap: a PATH_MAX buffer is too much for a kernel stack. The memory is taken without the lock, and again
    // when the name has grown meanwhile.
    let (mut path, mut now) = (Vec::new(), Vec::new());
    loop {
        let (a, b) = {
            let t = table.lock();
            let Some(e) = t.map.get(parent) else { return };
            (e.path.len(), e.now.as_ref().map_or(0, |n| n.len()))
        };
        if path.capacity() < a { path = Vec::with_capacity(a); } // bounded: EXE_PATH_MAX
        if now.capacity() < b { now = Vec::with_capacity(b); } // bounded: EXE_PATH_MAX
        let (mnt, id, has, moved) = {
            let t = table.lock();
            let Some(e) = t.map.get(parent) else { return };
            if path.capacity() < e.path.len() || now.capacity() < e.now.as_ref().map_or(0, |n| n.len()) { continue; }
            path.clear();
            path.extend_from_slice(&e.path);
            now.clear();
            if let Some(n) = &e.now { now.extend_from_slice(n); }
            (e.mnt, e.id, e.now.is_some(), e.moved)
        };
        let rec = ExeRec { path: core::mem::take(&mut path).into_boxed_slice(), now: has.then(|| core::mem::take(&mut now).into_boxed_slice()), moved, mnt, id, _text: None };
        let mut n = Node::new(child, rec);
        gap();
        // Last, so that nothing sleeps while only this frame has it.
        let old = {
            let mut t = table.lock();
            match t.map.get(parent) {
                // The program was moved since the copy, and [`moved`] does not know this entry.
                Some(e) if e.moved != n.val.moved => None,
                e => { n.val._text = e.and_then(|e| e._text.clone()); Some(t.map.insert(n)) }
            }
        };
        if old.is_some() { return; } // what was there is freed outside the lock
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    fn table(n: u32, path: &[u8]) -> Mutex<ExePaths> {
        let t = Mutex::new(ExePaths::new());
        for pid in 1..=n { add(&t, pid, path); }
        t
    }
    fn add(t: &Mutex<ExePaths>, pid: u32, path: &[u8]) {
        t.lock().map.insert(Node::new(pid, ExeRec { path: path.into(), now: None, moved: 0, mnt: None, id: None, _text: None }));
    }
    fn now(t: &Mutex<ExePaths>, pid: u32) -> Vec<u8> {
        let t = t.lock();
        let e = t.map.get(pid).unwrap();
        e.now.as_ref().unwrap_or(&e.path).to_vec()
    }

    #[test]
    fn names_follow() {
        let t = table(600, b"/t/d/p");
        add(&t, 700, b"/t/dd");
        moved(&t, b"/t/d", Some(b"/t/e"), false, || ());
        assert!((1..=600).all(|p| now(&t, p) == b"/t/e/p") && now(&t, 700) == b"/t/dd");
        // Both ways, and each only once.
        moved(&t, b"/t/e", Some(b"/t/dd"), true, || ());
        assert!((1..=600).all(|p| now(&t, p) == b"/t/dd/p") && now(&t, 700) == b"/t/e");
        moved(&t, b"/t/dd/p", None, false, || ());
        assert!((1..=600).all(|p| now(&t, p) == b"/t/dd/p (deleted)" && t.lock().get(p) == Some(b"/t/d/p")));
    }

    /// The program is moved while a child has only a copy of the entry.
    #[test]
    fn a_fork_that_a_move_overtakes() {
        let t = table(1, b"/t/a");
        let first = Cell::new(true);
        inherit(&t, 1, 2, || if first.take() { moved(&t, b"/t/a", Some(b"/t/longer"), false, || ()); });
        assert_eq!((now(&t, 1), now(&t, 2)), (b"/t/longer".to_vec(), b"/t/longer".to_vec()));
    }

    /// Forks in every window: each child has the new name in the end, and those of other programs do not make it any longer.
    #[test]
    fn forks_in_the_windows() {
        for (parent, more) in [(40, false), (1000, true)] {
            let t = table(40, b"/t/a");
            add(&t, 1000, b"/t/other");
            let (next, rounds) = (Cell::new(2000), Cell::new(0));
            moved(&t, b"/t/a", Some(b"/t/b"), false, || {
                next.set(next.get() + 1);
                rounds.set(rounds.get() + 1);
                assert!(rounds.get() < 1000);
                inherit(&t, parent, next.get(), || ());
            });
            // Two rounds for each entry: its length, then its name.
            if more { assert_eq!(rounds.get(), 80); }
            assert!(t.lock().map.values().all(|e| e.now.as_ref().unwrap_or(&e.path)[..] != *b"/t/a"));
        }
    }
}
