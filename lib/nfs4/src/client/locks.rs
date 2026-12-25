//! Byte-range locks on the server (LOCK, LOCKU, LOCKT).
//!
//! The caller decides between the programs of this machine; the server sees one lock owner per file, which holds the strongest lock
//! that any of them has on each byte. So a lock that another program here still needs is not given back, and a request is only sent
//! for what the server does not hold yet.
//!
//! A lock belongs to an open file of the server. The opens that were used for it (`carriers`) must stay open as long as there is a
//! lock, whoever closes the file: the caller asks [`Locks::carries`] before it closes one and closes them after [`Client::locks_done`].
//!
//! For one file the caller lets one task at a time in here. Recovery runs beside it: it changes `epoch` when it looks at what is held,
//! and a request answered in another epoch than it was made in is repeated.
use super::*;
use crate::lockmap::{self, Cover, Seg, EXCLUSIVE};
use core::cell::Cell;

pub struct Locks { fh: FileHandle, m: Mutex<LockSt>,
    /// Requests whose caller has gone. What follows could overtake them, so it waits for the last.
    pub(super) late: AtomicU32 }
struct LockSt { held: Vec<Seg>, carriers: Vec<Arc<Open>>, epoch: u32, lost: bool }

/// At most one of each: read only, write only, both.
const CARRIERS: usize = 3;

impl Locks {
    /// The server took the locks away (its lease ran out, or another client was faster after a restart).
    pub fn lost(&self) -> bool { self.m.lock().lost }
    /// `o` must not be closed yet.
    pub fn carries(&self, o: &Arc<Open>) -> bool { self.m.lock().carriers.iter().any(|c| Arc::ptr_eq(c, o)) }
    /// An open that allows a lock of this level.
    fn carrier(&self, level: u8) -> Option<Arc<Open>> {
        let need = if level == EXCLUSIVE { OPEN_WRITE } else { OPEN_READ };
        self.m.lock().carriers.iter().find(|c| c.access & need != 0).cloned()
    }
    /// Room for one [`Locks::note`]. Only the task that locks makes the list longer.
    fn reserve(&self) -> Res<Vec<Seg>> {
        let n = self.m.lock().held.len();
        let mut v = Vec::new();
        v.try_reserve_exact(lockmap::room(n)).map_err(|_| Error::NOMEM)?;
        Ok(v)
    }
    /// False: nothing noted, a recovery has looked at the list since `epoch`.
    fn note(&self, room: &mut Vec<Seg>, epoch: Option<u32>, start: u64, end: u64, f: impl Fn(u8, u8) -> (u8, u8)) -> bool {
        let mut m = self.m.lock();
        if epoch.is_some_and(|e| e != m.epoch) { return false; }
        lockmap::change(&m.held, room, start, end, f);
        core::mem::swap(&mut m.held, room);
        true
    }
    fn lose(&self) {
        let mut m = self.m.lock();
        m.epoch = m.epoch.wrapping_add(1);
        if m.held.is_empty() { return; }
        m.lost = true;
        // Perhaps the server still has some; they are given back like the others.
        for s in m.held.iter_mut() { s.min = 0; }
    }
}

fn enc_range(e: &mut Enc, start: u64, end: u64) { e.u64(start); e.u64(if end == u64::MAX { u64::MAX } else { end - start }); }

impl Client {
    /// Get ready to lock the file `fh`. The caller keeps one of these per file, until [`Client::locks_done`].
    pub fn new_locks(&self, fh: &FileHandle) -> Res<Arc<Locks>> {
        let mut carriers = Vec::new();
        carriers.try_reserve_exact(CARRIERS).map_err(|_| Error::NOMEM)?;
        let l = Arc::new(Locks { fh: *fh, late: AtomicU32::new(0), m: Mutex::new(LockSt { held: Vec::new(), carriers, epoch: 0, lost: false }) });
        let mut s = self.st.lock();
        s.locks.try_reserve(1).map_err(|_| Error::NOMEM)?;
        s.locks.push(l.clone());
        Ok(l)
    }

    /// If the server holds nothing for `l` any more, forget it: the opens that carried the locks.
    pub fn locks_done(&self, l: &Arc<Locks>) -> Option<Vec<Arc<Open>>> {
        if l.late.load(Ordering::Acquire) != 0 { return None; }
        let c = { let mut m = l.m.lock(); if !m.held.is_empty() { return None; } core::mem::take(&mut m.carriers) };
        let mut s = self.st.lock();
        if let Some(i) = s.locks.iter().position(|x| Arc::ptr_eq(x, l)) { s.locks.swap_remove(i); }
        Some(c)
    }

    fn wait_late(&self, l: &Locks) -> Res<()> {
        let start = self.env.now_ns();
        while l.late.load(Ordering::Acquire) != 0 {
            self.give_up(Who::User, start)?;
            self.pause_in(Who::User, 50 * MS, start)?;
        }
        Ok(())
    }

    /// Lock `[start, end)` for a program that has the file open as `o`. `local`: what the programs here have locked already.
    /// `Ok(true)`: the server was asked. `Err(Nfs(DENIED))`: another client is in the way. After an error the caller calls
    /// [`Client::settle_locks`], because a part may be locked.
    pub fn lock(&self, l: &Arc<Locks>, o: &Arc<Open>, start: u64, end: u64, level: u8, local: &Cover) -> Res<bool> {
        self.wait_late(l)?;
        if l.carrier(level).is_none() {
            let mut m = l.m.lock();
            if m.carriers.len() >= CARRIERS { return Err(Error::IO); }
            m.carriers.push(o.clone());
        }
        let (mut from, mut asked) = (start, false);
        loop {
            if l.lost() { return Err(Error::IO); }
            let Some((a, b, t)) = ({ let m = l.m.lock(); lockmap::step(&m.held, local, from, end, Some(level)) }) else { return Ok(asked) };
            let c = l.carrier(t).ok_or(Error::IO)?;
            self.lock_call(l, &c, a, b, t)?;
            (from, asked) = (b, true);
        }
    }

    /// Give back what the server holds beyond `local`.
    pub fn settle_locks(&self, l: &Arc<Locks>, local: &Cover) -> Res<()> {
        let mut from = 0;
        loop {
            let Some((a, b, t)) = ({ let m = l.m.lock(); lockmap::step(&m.held, local, from, u64::MAX, None) }) else { return Ok(()) };
            self.wait_late(l)?;
            from = b;
            if t == 0 { self.unlock(l, a, b)?; continue; }
            // Without an open for reading the stronger lock has to stay.
            if let Some(c) = l.carrier(t) { self.lock_call(l, &c, a, b, t)?; }
        }
    }

    fn unlock(&self, l: &Arc<Locks>, start: u64, end: u64) -> Res<()> {
        // From here on a recovery does not claim it again.
        l.note(&mut l.reserve()?, None, start, end, |_, max| (0, max));
        let mut done = l.reserve()?;
        // Servers differ in whether an unlock through one open covers the others, so each is asked.
        for i in 0..CARRIERS {
            let Some(o) = ({ let m = l.m.lock(); m.carriers.get(i).cloned() }) else { break };
            if o.m.lock().lock.is_none() { continue; }
            let sent = Cell::new(false);
            let r = self.run_as(Who::User, &o.cred, Shape::ONCE, Some(Late::Lock(l, &o)), &|b| {
                b.putfh(&l.fh);
                let lock = o.m.lock().lock;
                sent.set(lock.is_some());
                if let Some(s) = lock {
                    let e = b.op(op::LOCKU);
                    e.u32(READ_LT);
                    e.u32(0); // seqid, unused with sessions
                    s.enc(e);
                    enc_range(e, start, end);
                }
            }, &|r| { r.op(op::PUTFH)?; if sent.get() { r.op(op::LOCKU) } else { Ok(()) } });
            // An answer that refuses it: the lock is not there, or it goes with the open.
            if let Err(e @ Error::Os(_)) = r { return Err(e); }
        }
        l.note(&mut done, None, start, end, |_, _| (0, 0));
        Ok(())
    }

    /// One LOCK, and note the outcome.
    fn lock_call(&self, l: &Arc<Locks>, o: &Arc<Open>, start: u64, end: u64, level: u8) -> Res<()> {
        let mut tries = 0;
        let soft = match self.cfg.soft { Some(n) => self.env.now_ns().saturating_add(self.cfg.timeo_ns.saturating_mul(n as u64 + 1)), None => u64::MAX };
        // Memory for the outcome first: a lock nobody remembers would never be given back.
        let mut next = l.reserve()?;
        loop {
            let (gen, epoch) = (Cell::new(o.get()?.1), Cell::new(0));
            let r = self.run_as(Who::User, &o.cred, Shape::ONCE, Some(Late::Lock(l, o)), &|b| {
                epoch.set(l.m.lock().epoch);
                let (open, lock) = { let m = o.m.lock(); gen.set(m.gen); (m.sid.latest(), m.lock) };
                b.putfh(&l.fh);
                self.enc_lock(b, l, open, lock, start, end, level, false);
            }, &|r| { r.op(op::PUTFH)?; r.op(op::LOCK)?; r.stateid() });
            match r {
                Ok(sid) => {
                    { let mut m = o.m.lock(); if m.gen == gen.get() { m.lock = Some(sid.latest()); } }
                    if l.note(&mut next, Some(epoch.get()), start, end, |_, _| (level, level)) { return Ok(()); }
                }
                Err(e) if e.is_state() && tries < 5 => { tries += 1; self.regain(o, gen.get(), soft)?; }
                Err(Error::Nfs(s)) => return Err(Error::Nfs(s)),
                Err(e) => {
                    // Carried out or not, or later: anything between before and after.
                    l.note(&mut next, None, start, end, |min, max| (min.min(level), max.max(level)));
                    return Err(e);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enc_lock(&self, b: &mut Ops, l: &Locks, open: Stateid, lock: Option<Stateid>, start: u64, end: u64, level: u8, reclaim: bool) {
        // The types that announce a waiting client would need the callback channel.
        let kind = if level == EXCLUSIVE { WRITE_LT } else { READ_LT };
        let clid = self.st.lock().clientid;
        let e = b.op(op::LOCK);
        e.u32(kind);
        e.bool(reclaim);
        enc_range(e, start, end);
        e.bool(lock.is_none());
        match lock {
            // (The sequence numbers are unused with sessions.)
            Some(s) => { s.enc(e); e.u32(0); }
            None => { e.u32(0); open.enc(e); e.u32(0); Self::enc_owner(e, clid, l); }
        }
    }
    /// The file handle names the owner: the same for every lock of this client on the file, of fcntl(2) as of flock(2), so the server
    /// never sees a conflict between them. (Linux has an owner per program or open file, and there the two kinds do conflict.)
    fn enc_owner(e: &mut Enc, clid: u64, l: &Locks) { e.u64(clid); e.opaque(l.fh.as_bytes()); }

    /// Would a lock of `level` be refused, and because of which one: (start, end, exclusive).
    pub fn lock_test(&self, cred: &Cred, fh: &FileHandle, start: u64, end: u64, level: u8) -> Res<Option<(u64, u64, bool)>> {
        self.run(cred, Shape::READ, &|b| {
            let clid = self.st.lock().clientid;
            b.putfh(fh);
            let e = b.op(op::LOCKT);
            e.u32(if level == EXCLUSIVE { WRITE_LT } else { READ_LT });
            enc_range(e, start, end);
            e.u64(clid);
            e.opaque(fh.as_bytes());
        }, &|r| {
            r.op(op::PUTFH)?;
            match r.op(op::LOCKT) {
                Ok(()) => Ok(None),
                Err(Error::Nfs(st::DENIED)) => {
                    let (at, len, kind) = (r.d.u64()?, r.d.u64()?, r.d.u32()?);
                    if len == 0 || !(READ_LT..=WRITEW_LT).contains(&kind) { return Err(Error::IO); }
                    // (The largest offset there is means the end of the file.)
                    let end = at.checked_add(len).filter(|e| *e <= i64::MAX as u64).unwrap_or(u64::MAX);
                    if at > i64::MAX as u64 { return Err(Error::IO); }
                    Ok(Some((at, end, kind % 2 == 0)))
                }
                Err(e) => Err(e),
            }
        })
    }

    // ---- recovery, in the state thread ----

    fn all_locks(&self) -> Res<Vec<Arc<Locks>>> {
        let n = self.st.lock().locks.len();
        let mut v = Vec::new();
        v.try_reserve_exact(n + 16).map_err(|_| Error::NOMEM)?;
        let s = self.st.lock();
        if s.locks.len() > v.capacity() { return Err(Error::NOMEM); }
        v.extend(s.locks.iter().cloned());
        Ok(v)
    }
    /// The server knows us no longer: claim what it held for us. `refused`: opens it did not give back.
    pub(super) fn reclaim_locks(&self, refused: &[Arc<Open>]) -> Res<()> {
        for l in self.all_locks()? {
            let mut segs: Vec<Seg> = Vec::new();
            loop {
                let n = l.m.lock().held.len();
                segs.try_reserve_exact(n).map_err(|_| Error::NOMEM)?;
                let mut m = l.m.lock();
                if m.held.len() > segs.capacity() { continue; }
                m.epoch = m.epoch.wrapping_add(1);
                segs.extend(m.held.iter().filter(|s| s.min > 0));
                break;
            }
            let mut ok = !l.lost();
            for s in &segs {
                if !ok { break; }
                let Some(o) = l.carrier(s.min).filter(|o| !refused.iter().any(|r| Arc::ptr_eq(r, o))) else { ok = false; break };
                let r = self.run_as(Who::State, &o.cred, Shape::ONCE, None, &|b| {
                    let (open, lock) = { let m = o.m.lock(); (m.sid.latest(), m.lock) };
                    b.putfh(&l.fh);
                    self.enc_lock(b, &l, open, lock, s.start, s.end, s.min, true);
                }, &|r| { r.op(op::PUTFH)?; r.op(op::LOCK)?; r.stateid() });
                match r {
                    Ok(sid) => o.m.lock().lock = Some(sid.latest()),
                    Err(e) if transient(e) => return Err(e),
                    Err(_) => ok = false,
                }
            }
            if ok {
                let mut m = l.m.lock();
                for s in m.held.iter_mut() { s.max = s.min; }
                m.held.retain(|s| s.max > 0);
            } else if !l.lost() {
                l.lose();
                if l.lost() { self.env.log("nfs: file locks could not be regained from the server"); }
            }
        }
        Ok(())
    }
    /// The locks that `o` carried are gone.
    pub(super) fn lose_locks_of(&self, o: &Arc<Open>) -> Res<()> {
        for l in self.all_locks()? {
            if l.carries(o) && !l.lost() {
                l.lose();
                if l.lost() { self.env.log("nfs: the server took file locks away"); }
            }
        }
        Ok(())
    }
}
