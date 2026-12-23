//! Directory slots changed in memory, laid over the device until a commit writes them.
//!
//! Every changed sector is kept twice: as the device has it (`base`) and as the file system sees it (`cur`). A change is
//! logged with the commit phase it belongs to; writing a phase applies its log to `base` and writes the sectors touched, so
//! one sector can hold changes of several phases without a later one reaching the device early. The writer guarantees that
//! two changes of one slot are never logged against the phase order (`rw.rs`, `NeedCommit`); after the last phase `base`
//! equals `cur`.
use crate::dev::{BlockDev, BlockDevMut};
use crate::error::{Error, Result};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::RefCell;

/// Before the directory entries: the source name of a rename that replaces an existing file.
pub const P_LINK: usize = 0;
/// New names, sizes, start clusters.
pub const P_ENTRY: usize = 1;
/// Removed names.
pub const P_DEL: usize = 2;
pub const PHASES: usize = 3;

struct Sec {
    base: Vec<u8>,
    cur: Vec<u8>,
    touched: bool,
}

struct Slot {
    off: u64,
    data: [u8; 32],
}

#[derive(Default)]
struct Inner {
    secs: BTreeMap<u64, Sec>,
    log: [Vec<Slot>; PHASES],
}

pub struct Staged<D> {
    dev: D,
    ss: usize,
    st: RefCell<Inner>,
}

/// Position in the logs, for undoing an operation that failed half way.
#[derive(Clone, Copy)]
pub struct Mark([usize; PHASES]);

fn put(sec: &mut [u8], at: usize, data: &[u8; 32]) {
    if let Some(d) = sec.get_mut(at..at + 32) {
        d.copy_from_slice(data);
    }
}

impl<D: BlockDevMut> Staged<D> {
    pub fn new(dev: D) -> Staged<D> {
        Staged { dev, ss: 512, st: RefCell::new(Inner::default()) }
    }
    /// The volume's sector size: the unit of the copies and of every write.
    pub fn set_sector(&mut self, ss: u32) {
        self.ss = ss as usize;
    }
    /// The device itself, without the changes.
    pub fn raw(&self) -> &D {
        &self.dev
    }

    /// Replace the slot at device offset `off` (a multiple of 32) in `phase`.
    pub fn slot(&self, phase: usize, off: u64, data: &[u8; 32]) -> Result<()> {
        let ss = self.ss as u64;
        let (no, at) = (off / ss, (off % ss) as usize);
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let log = st.log.get_mut(phase).ok_or(Error::OutOfRange)?;
        log.try_reserve(1).map_err(|_| Error::NoMem)?;
        if !st.secs.contains_key(&no) {
            let mut base = crate::util::zeroed(self.ss, 4096)?;
            let mut cur = crate::util::zeroed(self.ss, 4096)?;
            self.dev.read_at(no * ss, &mut base)?;
            cur.copy_from_slice(&base);
            st.secs.insert(no, Sec { base, cur, touched: false });
        }
        if let Some(s) = st.secs.get_mut(&no) {
            put(&mut s.cur, at, data);
        }
        log.push(Slot { off, data: *data });
        Ok(())
    }

    pub fn mark(&self) -> Mark {
        let st = self.st.borrow();
        let mut m = [0; PHASES];
        for (m, l) in m.iter_mut().zip(&st.log) {
            *m = l.len();
        }
        Mark(m)
    }

    /// Forget every change logged after `m`.
    pub fn rollback(&self, m: Mark) {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        if st.log.iter().zip(m.0).all(|(l, n)| l.len() == n) {
            return;
        }
        for s in st.secs.values_mut() {
            s.cur.copy_from_slice(&s.base);
        }
        for (l, n) in st.log.iter_mut().zip(m.0) {
            l.truncate(n);
            for p in l.iter() {
                if let Some(s) = st.secs.get_mut(&(p.off / self.ss as u64)) {
                    put(&mut s.cur, (p.off % self.ss as u64) as usize, &p.data);
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.st.borrow().log.iter().all(|l| l.is_empty())
    }
    pub fn phase_empty(&self, phase: usize) -> bool {
        self.st.borrow().log.get(phase).map_or(true, |l| l.is_empty())
    }
    /// Memory held by the sector copies, in bytes.
    pub fn held(&self) -> usize {
        self.st.borrow().secs.len() * 2 * self.ss
    }

    /// Write the changes of `phase` to the device, adjacent sectors in one request (`io` = scratch space, at least a sector).
    pub fn write_phase(&self, phase: usize, io: &mut [u8]) -> Result<()> {
        let mut st = self.st.borrow_mut();
        let Inner { secs, log } = &mut *st;
        let ss = self.ss;
        for p in log.get(phase).ok_or(Error::OutOfRange)? {
            if let Some(s) = secs.get_mut(&(p.off / ss as u64)) {
                put(&mut s.base, (p.off % ss as u64) as usize, &p.data);
                s.touched = true;
            }
        }
        let (mut start, mut n) = (0u64, 0usize);
        for (no, s) in secs.iter_mut() {
            if !core::mem::take(&mut s.touched) {
                continue;
            }
            if n > 0 && (start + (n / ss) as u64 != *no || n + ss > io.len()) {
                self.dev.write_at(start * ss as u64, io.get(..n).ok_or(Error::OutOfRange)?)?;
                n = 0;
            }
            if n == 0 {
                start = *no;
            }
            io.get_mut(n..n + ss).ok_or(Error::OutOfRange)?.copy_from_slice(&s.base);
            n += ss;
        }
        if n > 0 {
            self.dev.write_at(start * ss as u64, io.get(..n).ok_or(Error::OutOfRange)?)?;
        }
        Ok(())
    }

    /// All phases are on the device: the copies are not needed any more.
    pub fn clear(&self) {
        let mut st = self.st.borrow_mut();
        debug_assert!(st.secs.values().all(|s| s.base == s.cur));
        st.secs.clear();
        for l in st.log.iter_mut() {
            l.clear();
        }
    }
}

impl<D: BlockDev> BlockDev for Staged<D> {
    fn len_bytes(&self) -> u64 {
        self.dev.len_bytes()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let st = self.st.borrow();
        let ss = self.ss as u64;
        let end = off.checked_add(buf.len() as u64).ok_or(Error::Io)?;
        // a small read inside one changed sector (the common case while a directory is being changed) skips the device
        if let Some(s) = st.secs.get(&(off / ss)) {
            if end <= (off / ss + 1) * ss {
                let at = (off % ss) as usize;
                buf.copy_from_slice(s.cur.get(at..at + buf.len()).ok_or(Error::Io)?);
                return Ok(());
            }
        }
        self.dev.read_at(off, buf)?;
        if buf.is_empty() || st.secs.is_empty() {
            return Ok(());
        }
        for (no, s) in st.secs.range(off / ss..=(end - 1) / ss) {
            let (a, b) = ((no * ss).max(off), ((no + 1) * ss).min(end));
            let src = s.cur.get((a - no * ss) as usize..(b - no * ss) as usize).ok_or(Error::Io)?;
            buf.get_mut((a - off) as usize..(b - off) as usize).ok_or(Error::Io)?.copy_from_slice(src);
        }
        Ok(())
    }
}
