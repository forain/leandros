//! Record locks: the kernel's table decides between the programs here, the server between the machines.
//!
//! A lock is set under the file's lock gate: look for a local conflict, ask the server for what it does not hold yet, note it in the
//! table. Whatever makes the table shorter (an unlock, a close, the end of a process) is followed by `settle`, which gives back what
//! nobody needs any more; where the task must not wait, the flush thread does it.
use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::*;
use nfs4::lockmap::{Cover, EXCLUSIVE, SHARED};
use nfs4::proto::st as nst;
use nfs4::{Error, Locks, Open};

use crate::fs::NfsFs;
use crate::kenv;

impl NfsFs {
    /// What the programs here have locked in the file, of the kinds that the server gets to know.
    fn cover(&self, ino: Ino) -> R<Cover> {
        let mut v: Vec<(u64, u64, bool)> = Vec::new();
        if !kenv::file_locks(&self.sv, ino.0, self.o.lock_posix, self.o.lock_flock, &mut v) { return Err(ENOMEM); }
        Cover::new(&v).ok_or(ENOMEM)
    }
    fn locks(&self, ino: Ino) -> Option<Arc<Locks>> { self.node(ino.0, |n| n.locks.clone()).ok().flatten() }
    /// The server has taken a lock away on which a program here still relies: its data must not be read or written as if it had it.
    pub(crate) fn locks_lost(&self, ino: Ino) -> bool { self.locks(ino).is_some_and(|l| l.lost()) }

    pub(crate) fn do_set_lock(&self, ino: Ino, fh: Fh, start: u64, end: u64, want: Option<bool>, local: &mut dyn LocalLock) -> R<bool> {
        let _g = self.lock_gate_of(ino)?;
        let Some(exclusive) = want else {
            // Who gets the lock next must find the data. (An error is reported by fsync and close.)
            let _ = self.flush_inode(ino, None);
            local.set()?;
            self.settle(ino);
            return Ok(true);
        };
        let o = self.open_of(ino, fh, false)?;
        if local.busy()? {
            // (flock: the old lock is gone.)
            let _ = self.flush_inode(ino, None);
            self.settle(ino);
            return Ok(false);
        }
        let mut cover = self.cover(ino)?;
        if self.locks_lost(ino) {
            self.settle(ino);
            // Only when nobody relies on the lost ones any more, new ones are possible.
            if self.locks_lost(ino) { return Err(EIO); }
            cover = self.cover(ino)?;
        }
        let l = match self.locks(ino) {
            Some(l) => l,
            None => {
                let l = self.c.new_locks(&self.fh(ino)?).map_err(|e| self.err(e))?;
                if let Err(e) = self.node(ino.0, |n| n.locks = Some(l.clone())) { let _ = self.c.locks_done(&l); return Err(e); }
                l
            }
        };
        // What was written without the lock goes out before it, as on Linux.
        let _ = self.flush_inode(ino, None);
        match self.c.lock(&l, &o, start, end, if exclusive { EXCLUSIVE } else { SHARED }, &cover) {
            Ok(asked) => {
                if asked {
                    // Others may have written until now, whatever the change number says.
                    self.drop_clean_pages(ino);
                    self.expire(ino, false);
                    self.sv.drop_inode(ino.0);
                }
                let r = local.set();
                // Weaker than before, or refused after all.
                if r != Ok(false) { self.settle(ino); }
                r.map(|_| true)
            }
            Err(e) => {
                self.settle(ino);
                if e == Error::Nfs(nst::DENIED) { Ok(false) } else { Err(self.failed(ino, e)) }
            }
        }
    }

    pub(crate) fn do_test_lock(&self, ino: Ino, fh: Fh, start: u64, end: u64, exclusive: bool) -> R<Option<(u64, u64, bool)>> {
        let o = self.open_of(ino, fh, false)?;
        self.c.lock_test(o.cred(), &o.fh, start, end, if exclusive { EXCLUSIVE } else { SHARED }).map_err(|e| self.failed(ino, e))
    }

    /// A lock of the file has gone from the table. Does not sleep.
    pub(crate) fn locks_due(&self, ino: Ino) {
        if self.node(ino.0, |n| { n.lock_due = n.locks.is_some(); n.lock_due }) == Ok(true) { nfs4::env::signal(&*self.env, &self.fl.ev); }
    }
    /// A descriptor was closed: its locks are given back before close(2) returns, if the server answers.
    pub(crate) fn locks_closed(&self, ino: Ino) {
        if self.locks(ino).is_none() { return; }
        match self.lock_gate_of(ino) {
            Ok(_g) => {
                // The data first, also what was written through another descriptor: the close of any of them ends the program's
                // locks, and the next holder reads from the server.
                let _ = self.flush_inode(ino, None);
                self.settle(ino);
            }
            Err(_) => self.locks_due(ino),
        }
    }
    /// For the flush thread: what the others left.
    pub(crate) fn settle_due(&self) {
        while let Some(i) = { let mut s = self.st.lock(); s.nodes.iter_mut().find(|(_, n)| n.lock_due).map(|(i, n)| { n.lock_due = false; *i }) } {
            let Ok(_g) = self.lock_gate_of(Ino(i)) else { return };
            // The data first: until the server has it, nobody else may have the lock.
            let _ = self.flush_inode(Ino(i), None);
            if !self.settle_quietly(Ino(i)) {
                // Again in the next round, not at once.
                let _ = self.node(i, |n| n.lock_due = n.locks.is_some());
                return;
            }
        }
    }

    /// Give the server back what the table no longer has; the caller holds the lock gate. What does not work now is left for later.
    fn settle(&self, ino: Ino) { if !self.settle_quietly(ino) { self.locks_due(ino); } }
    fn settle_quietly(&self, ino: Ino) -> bool {
        let Some(l) = self.locks(ino) else { return true };
        let Ok(cover) = self.cover(ino) else { return false };
        if self.c.settle_locks(&l, &cover).is_err() { return false; }
        if !cover.is_empty() { return true; }
        let Some(opens) = self.c.locks_done(&l) else { return true };
        // The opens that had to stay for the locks although their files were closed.
        let mut idle: [Option<Arc<Open>>; 4] = [const { None }; 4];
        let _ = self.node(ino.0, |n| {
            n.locks = None;
            n.lock_due = false;
            let unused = opens.iter().filter(|o| !n.handles.values().filter_map(|h| h.open.as_ref()).chain(n.keep.as_ref()).any(|x| Arc::ptr_eq(x, o)));
            for (d, o) in idle.iter_mut().zip(unused) { *d = Some(o.clone()); }
        });
        for o in idle.iter().flatten() { self.c.close_soon(o); }
        self.reap(ino);
        true
    }
    /// End of the mount: nobody has a lock any more.
    pub(crate) fn drop_all_locks(&self) {
        let v: Vec<Arc<Locks>> = self.st.lock().nodes.values_mut().filter_map(|n| n.locks.take()).collect();
        for l in v { let _ = self.c.settle_locks(&l, &Cover::default()); }
    }
}
