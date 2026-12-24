//! File data of a read-write mount (`xfs.rw_data=1`): write, truncate, fallocate, stores through mappings, write-back and fsync.
//! The pages are the kernel's page cache; the transactions are `xfs_log::ops_data`.
//!
//! Locks, outer first:
//! * `io` (by inode): writers, truncate and fallocate of a file. It is held while the caller's memory is copied. Write-back never
//!   takes it.
//! * `wb`: whoever writes data to the device, or takes blocks away from a file or makes them unwritten. Nobody fills the page cache
//!   or looks at user memory under it. Its content is the bounce buffer: the pages can be stored to while the device reads.
//! * the transaction mutex. Then `ext`, `files` and `forks`, which are leaves.
//!
//! A block shows data only when the data is on the device: new blocks are unwritten, the data goes out, then a transaction
//! makes them written and raises the size. The log puts a cache flush in front of every commit record, so what a transaction
//! relies on is durable before it.
//!
//! The size in the inode follows the data as well: while pages behind it wait to be written it stays where it is, so that a file
//! that grows never ends in zeros after a power loss. For that, a page behind the size in the inode is dirty as long as its data
//! is not covered by it (`File::loggable`).
//!
//! Readers use the block map in `forks`, which goes in only under the transaction mutex and goes out before a change starts. `gen`
//! moves after that, before blocks are taken away: a reader that sees it move after its read starts over.
use super::*;
use crate::rw::Rw;
use fscore::{Cx, DirtyPage, Errno, R};
use xfs_log::bmap::{load_ro, Ext, Fork};
use xfs_log::ns::Now;
use xfs_log::ops_data::{DataIo, DIFLAG_APPEND, DIFLAG_PREALLOC, FALLOC_KEEP_SIZE, FALLOC_PUNCH_HOLE, FALLOC_ZERO_RANGE, MAX_FILE_SIZE};

const IO_LOCKS: usize = 64;
/// The bounce buffer: one device write carries at most this much.
const BOUNCE: usize = 256 << 10;
/// A long write maps and copies this much at a time.
const CHUNK: usize = 1 << 20;
/// Block maps kept.
const FORKS_MAX: usize = 64;
/// Blocks mapped ahead of a file that grows at its end: as many as it has, within these bounds.
const AHEAD_MIN: u64 = 16;
const AHEAD_MAX: u64 = 2048;
/// Blocks fallocate maps in one hold of the transaction mutex.
const FALLOC_STEP: u64 = 1 << 15;
const BS: u64 = BLOCK as u64;
const ENOSPC: i32 = -28;
const ALL: u64 = u64::MAX / 2;

/// What a file has in memory that its inode does not say yet.
#[derive(Clone, Copy)]
struct FileSt {
    size: u64,
    /// The size in the inode (as the log has it).
    disk: u64,
    /// The end of a write under way: its pages may go out before `size` says so.
    wend: u64,
    /// Write-back took pages behind `size` while the write under way was still copying.
    early: bool,
    /// Without the pages that wait to be written the file reads as zeros between these two (a truncate or fallocate made it longer).
    zeros: (u64, u64),
    /// The time of the last change of the data, not in the inode yet.
    stamp: Option<Now>,
    /// Blocks for whose conversion space is set aside, as far as they are unwritten.
    acc: (u64, u64),
    /// Blocks past the end may be there: given back when the file is closed.
    ahead: bool,
}

pub(crate) struct Data {
    io: [kenv::TxMutex<()>; IO_LOCKS],
    wb: kenv::TxMutex<Vec<u8>>,
    ext: kenv::TxMutex<DataIo>,
    files: kenv::TxMutex<BTreeMap<u64, FileSt>>,
    /// `files` has entries (looked at without the lock).
    any: AtomicUsize,
    /// Most recent last. Reserved at mount: nothing is allocated under the spin lock.
    forks: Mutex<Vec<(u64, Arc<Fork>)>>,
    gen: AtomicU64,
}

#[cfg(feature = "host")]
static BREAK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Blocks are made written, durably, before the data goes out.
#[cfg(feature = "host")]
pub const DATA_BREAK_CONVERT_FIRST: u32 = 1;
/// The rest of the last block stays as it is when the size changes.
#[cfg(feature = "host")]
pub const DATA_BREAK_NO_TAIL_ZERO: u32 = 2;
/// The size is logged as it is in memory, whatever waits to be written.
#[cfg(feature = "host")]
pub const DATA_BREAK_SIZE_PAST_DIRTY: u32 = 4;
/// Holes that write-back found under dirty pages (there should be none).
#[cfg(feature = "host")]
static HOLES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "host")]
pub fn holes_met() -> u64 { HOLES.load(Ordering::Relaxed) }
#[cfg(feature = "host")]
pub fn set_data_break(v: u32) { BREAK.store(v, Ordering::Relaxed); }
#[cfg(feature = "host")]
fn broken(v: u32) -> bool { BREAK.load(Ordering::Relaxed) & v != 0 }

fn blocks(bytes: u64) -> u64 { bytes.div_ceil(BS) }
fn er(e: i32) -> Errno { Errno(-e) }

/// Is every block of [b0, b1) mapped, and either written or in `acc`?
fn ready(f: &Fork, b0: u64, b1: u64, acc: (u64, u64)) -> bool {
    let mut b = b0;
    while b < b1 {
        let Some(e) = f.lookup(b) else { return false };
        let to = e.end().min(b1);
        if e.unw && !(acc.0 <= b && to <= acc.1) { return false; }
        b = to;
    }
    true
}

/// Unwritten blocks of [b0, b1) outside `acc`.
fn unready(f: &Fork, b0: u64, b1: u64, acc: (u64, u64)) -> u64 {
    let i = f.exts.partition_point(|e| e.end() <= b0);
    f.exts[i..].iter().take_while(|e| e.off < b1).filter(|e| e.unw).map(|e| {
        let (s, t) = (e.off.max(b0), e.end().min(b1));
        (t - s) - t.min(acc.1).saturating_sub(s.max(acc.0)).min(t - s)
    }).sum()
}

/// Does a written extent reach past block `first` and start below `to`?
fn written_past(f: &Fork, first: u64, to: u64) -> bool {
    let i = f.exts.partition_point(|e| e.end() <= first);
    f.exts[i..].iter().take_while(|e| e.off < to).any(|e| !e.unw)
}

/// Where the first extent behind block `b`, which is in none, starts.
fn next_ext(f: &Fork, b: u64) -> u64 { f.exts.get(f.exts.partition_point(|e| e.end() <= b)).map_or(ALL, |e| e.off) }

impl Data {
    /// None: no memory.
    pub(crate) fn new(xl: &XLog<rw::KDev>) -> Option<Data> {
        let (mut b, mut forks) = (Vec::new(), Vec::new());
        b.try_reserve_exact(BOUNCE).ok()?;
        b.resize(BOUNCE, 0);
        forks.try_reserve_exact(FORKS_MAX).ok()?;
        Some(Data {
            io: core::array::from_fn(|_| kenv::TxMutex::new(())),
            wb: kenv::TxMutex::new(b),
            ext: kenv::TxMutex::new(DataIo::new(xl)),
            files: kenv::TxMutex::new(BTreeMap::new()),
            any: AtomicUsize::new(0),
            forks: Mutex::new(forks),
            gen: AtomicU64::new(0),
        })
    }
    fn io(&self, ino: u64) -> &kenv::TxMutex<()> { &self.io[(ino ^ ino >> 6) as usize % IO_LOCKS] }
    fn state(&self, ino: u64) -> Option<FileSt> {
        if self.any.load(Ordering::Acquire) == 0 { return None; }
        self.files.lock().get(&ino).copied()
    }
    fn fork_get(&self, ino: u64) -> Option<Arc<Fork>> { self.forks.lock().iter().find(|e| e.0 == ino).map(|e| e.1.clone()) }
    fn fork_forget(&self, ino: u64) {
        let mut g = self.forks.lock();
        let at = g.iter().position(|e| e.0 == ino);
        let old = at.map(|i| g.remove(i));
        drop(g);
        drop(old);
    }
    /// Forget every block map (drop_caches, memory is short). How many there were.
    pub(crate) fn drop_forks(&self) -> usize { (0..FORKS_MAX).take_while(|_| { let old = self.forks.lock().pop(); old.is_some() }).count() }
    /// The inode is about to be freed: nothing of it stays. Under the transaction mutex; the caller holds `wb` ([`Data::blocks_go`]).
    pub(crate) fn forget(&self, xl: &mut XLog<rw::KDev>, ino: u64) {
        self.fork_forget(ino);
        self.gen.fetch_add(1, Ordering::AcqRel);
        let mut g = self.files.lock();
        g.remove(&ino);
        self.any.store(g.len(), Ordering::Release);
        drop(g);
        // (it only fails when the volume cannot be read; too much stays set aside then)
        let _ = self.ext.lock().aside_drop(xl, ino);
    }
    /// Held while blocks of a file are freed: no write-back can be on its way to them.
    pub(crate) fn blocks_go<T>(&self, f: impl FnOnce() -> T) -> T { let _wb = self.wb.lock(); f() }
    /// What the attributes of `ino` are, as far as the inode does not say it yet.
    pub(crate) fn overlay(&self, ino: u64, a: &mut fscore::Attr) {
        let Some(st) = self.state(ino) else { return };
        a.size = st.size;
        if let Some(t) = st.stamp {
            let t = t.0.saturating_mul(1_000_000_000).saturating_add(t.1 as i64);
            (a.mtime_ns, a.ctime_ns) = (t, a.ctime_ns.max(t));
        }
    }
    /// Log the time a write left behind, before a change of the attributes that must come after it. In the hold of that change.
    pub(crate) fn log_stamp(&self, m: &XMount, xl: &mut XLog<rw::KDev>, ino: u64) -> core::result::Result<(), LogError> {
        let Some(t) = self.state(ino).and_then(|s| s.stamp) else { return Ok(()) };
        m.cache_forget(ino);
        self.fork_forget(ino);
        let mut x = self.ext.lock();
        x.now = t;
        x.convert_size(xl, ino, &[], 0, true)?;
        drop(x);
        if let Some(s) = self.files.lock().get_mut(&ino) { if s.stamp == Some(t) { s.stamp = None; } }
        Ok(())
    }
}

/// One file of one mount, what every call below works on.
#[derive(Clone, Copy)]
pub(crate) struct File<'a> { pub m: &'a XMount, pub rw: &'a Rw, pub d: &'a Data, pub ino: u64 }

impl<'a> File<'a> {
    /// EROFS: the mount does not write data (`xfs.rw_data=0`).
    pub(crate) fn new(m: &'a XMount, ino: u64) -> R<File<'a>> {
        let rw = m.rw.as_ref().ok_or(fscore::EROFS)?;
        Ok(File { m, rw, d: rw.data.as_ref().ok_or(fscore::EROFS)?, ino })
    }

    /// One hold of the transaction mutex that changes the inode. `strict` as in [`Rw::locked`].
    fn step<T>(&self, strict: bool, f: impl FnOnce(&mut XLog<rw::KDev>, &mut DataIo) -> core::result::Result<T, LogError>) -> core::result::Result<T, i32> {
        self.rw.with_data(strict, |xl| {
            self.d.fork_forget(self.ino);
            self.m.cache_forget(self.ino);
            let r = { let mut x = self.d.ext.lock(); x.now = kenv::realtime(); f(xl, &mut x) };
            self.rw.publish(xl);
            r
        })
    }
    /// [`step`](Self::step) that takes blocks away or makes them unwritten. The caller holds `wb`.
    fn step_away<T>(&self, f: impl FnOnce(&mut XLog<rw::KDev>, &mut DataIo) -> core::result::Result<T, LogError>) -> core::result::Result<T, i32> {
        self.step(false, |xl, x| { self.d.gen.fetch_add(1, Ordering::AcqRel); f(xl, x) })
    }

    fn fork(&self, strict: bool) -> core::result::Result<Arc<Fork>, i32> {
        if let Some(f) = self.d.fork_get(self.ino) { return Ok(f); }
        self.rw.read_mode(strict, |xl| {
            // another one may have been here since: a second entry would outlive the next change of the file
            if let Some(f) = self.d.fork_get(self.ino) { return Ok(f); }
            let f = Arc::new(load_ro(xl, self.ino)?.0);
            let mut g = self.d.forks.lock();
            let old = if g.len() >= FORKS_MAX { Some(g.remove(0)) } else { None };
            g.push((self.ino, f.clone()));
            drop(g);
            drop(old);
            Ok(f)
        })
    }

    /// The state of the file, made from its inode when there is none. The caller holds `io`.
    fn open_state(&self) -> R<FileSt> {
        if let Some(s) = self.d.state(self.ino) { return Ok(s); }
        let ip = self.m.iget(self.ino).map_err(er)?;
        if !ip.d.is_reg() { return Err(fscore::EINVAL); }
        if ip.d.size > MAX_FILE_SIZE { return Err(er(EUCLEAN)); }
        let s = FileSt { size: ip.d.size, disk: ip.d.size, wend: 0, early: false, zeros: (0, 0), stamp: None, acc: (0, 0), ahead: false };
        let mut g = self.d.files.lock();
        g.insert(self.ino, s);
        self.d.any.store(g.len(), Ordering::Release);
        Ok(s)
    }
    fn update(&self, f: impl FnOnce(&mut FileSt)) { if let Some(s) = self.d.files.lock().get_mut(&self.ino) { f(s); } }

    /// How much of the size may go into the inode. Pages behind the size there that wait to be written hold it back; what they
    /// cover is logged by their write-back. `s` was read before this looks at the pages: a write makes its pages dirty first and
    /// the file longer then.
    fn loggable(&self, s: &FileSt) -> u64 {
        #[cfg(feature = "host")]
        if broken(DATA_BREAK_SIZE_PAST_DIRTY) { return s.size; }
        let base = (if s.disk >= s.zeros.0 { s.disk.max(s.zeros.1) } else { s.disk }).min(s.size);
        let waits = base < s.size && self.rw.names.pages.first_dirty(self.ino, base / BS).is_some_and(|p| p < blocks(s.size));
        if waits { base } else { s.size }
    }
    /// With nothing dirty behind the size in the inode, the rest of the file reads as zeros. The caller holds `io`.
    fn rest_is_zeros(&self) {
        let Some(s) = self.d.state(self.ino) else { return };
        if self.rw.names.pages.first_dirty(self.ino, s.disk / BS).is_none() { self.update(|n| n.zeros = (0, n.size)); }
    }
    /// The file gets longer without data. The caller holds `io`.
    fn grow(&self, new: u64) {
        self.rest_is_zeros();
        self.update(|s| {
            if s.zeros.1 != s.size { s.zeros.0 = s.size; }
            s.zeros.1 = new;
            s.size = new;
        });
    }
    /// A write made [from, to) longer while write-back took pages of it. Those may have become clean without the size in the inode,
    /// or are about to: they are written once more. One that left the cache is on the device as it is. The caller holds `io`.
    fn write_again(&self, from: u64, to: u64) {
        let mut out = 0;
        for pg in from / BS..blocks(to) { if !self.rw.names.pages.redirty(self.ino, pg) { out = ((pg + 1) * BS).min(to); } }
        if out != 0 { self.update(|s| s.zeros = (0, s.zeros.1.max(out))); }
    }

    /// Nothing waits to be written and nothing can store to the file by itself.
    fn quiet(&self) -> bool { !self.rw.names.pages.dirty(self.ino) && !self.rw.names.pages.mapped(self.ino) }

    /// The disk is full: write the file back, which turns what was set aside into what is really used. True: worth another try.
    /// The caller holds at most `io`.
    fn make_space(&self) -> bool {
        let had = self.rw.names.pages.dirty(self.ino);
        let _ = self.rw.names.pages.write_back(self.ino);
        if !self.quiet() { return had; }
        self.update(|s| s.acc = (0, 0));
        self.step(false, |xl, x| x.aside_drop(xl, self.ino)).is_ok()
    }

    // ── behind the end ──

    /// Zero the rest of the block in which `at` is, on the device. A block that is not written reads as zeros already.
    fn zero_tail(&self, b: &mut [u8], at: u64) -> R<()> {
        let off = (at % BS) as usize;
        #[cfg(feature = "host")]
        if broken(DATA_BREAK_NO_TAIL_ZERO) { return Ok(()); }
        if off == 0 { return Ok(()); }
        let f = self.fork(false).map_err(er)?;
        let Some(e) = f.lookup(at / BS).filter(|e| !e.unw) else { return Ok(()) };
        let byte = self.m.fs.sb.fsb_daddr(e.fsb + (at / BS - e.off)) * 512;
        let b = &mut b[..BLOCK];
        self.m.fs.dev().raw(byte, b).map_err(|_| fscore::EIO)?;
        if b[off..].iter().all(|x| *x == 0) { return Ok(()); }
        b[off..].fill(0);
        self.rw.write_data(byte, b).map_err(er)
    }

    /// Before the size goes from `size` to `to`: what lies in between must read as zeros. That is the rest of the last block, and
    /// written blocks that a truncate had no time to free. `wb`: the bounce buffer.
    fn clear_behind(&self, wb: &mut [u8], size: u64, to: u64) -> R<()> {
        self.zero_tail(wb, size)?;
        if written_past(&*self.fork(false).map_err(er)?, blocks(size), blocks(to)) {
            self.step_away(|xl, x| x.clear_past_eof(xl, self.ino, size, to)).map_err(er)?;
            self.update(|s| s.acc = (0, 0));
        }
        Ok(())
    }

    // ── write ──

    /// `at`: None appends. Returns the bytes written and where.
    pub(crate) fn write(&self, at: Option<u64>, src: *const u8, len: usize, cx: &Cx) -> R<(usize, u64)> {
        let _io = self.d.io(self.ino).lock();
        let pos = match at { Some(p) => p, None => self.open_state()?.size };
        if len == 0 { return Ok((0, pos)); }
        if pos >= MAX_FILE_SIZE { return Err(fscore::errno::EFBIG); }
        let len = (len as u64).min(MAX_FILE_SIZE - pos) as usize;
        let mut done = 0usize;
        while done < len {
            // (a chunk ends at a multiple of its size, so that the later ones are whole blocks)
            let n = (CHUNK - ((pos + done as u64) % CHUNK as u64) as usize).min(len - done);
            // SAFETY: inside the caller's buffer of `len` bytes.
            match self.write_chunk(pos + done as u64, unsafe { src.add(done) }, n, cx) {
                Ok(w) => { done += w; if w < n { break; } }
                Err(e) => if done == 0 { return Err(e) } else { break },
            }
            if done < len && kenv::killed() { break; }
        }
        Ok((done, pos))
    }

    /// At most [`CHUNK`] bytes. The caller holds `io`.
    fn write_chunk(&self, pos: u64, src: *const u8, n: usize, cx: &Cx) -> R<usize> {
        let st = self.open_state()?;
        let end = pos + n as u64;
        if end > st.size && (pos > st.size || written_past(&*self.fork(true).map_err(er)?, blocks(st.size), blocks(end))) {
            let mut wb = self.d.wb.lock();
            self.clear_behind(&mut wb, st.size, end)?;
        }
        let (b0, b1) = (pos / BS, blocks(end));
        let n = if ready(&*self.fork(true).map_err(er)?, b0, b1, st.acc) { n } else {
            let ahead = if pos == st.size && pos != 0 && end > st.size { blocks(st.size).clamp(AHEAD_MIN, AHEAD_MAX) } else { 0 };
            let got = match self.reserve(b0, b1, ahead) {
                Err(ENOSPC) if self.make_space() => self.reserve(b0, b1, 0),
                r => r,
            }.map_err(er)?;
            ((got * BS).min(end) - pos) as usize
        };
        // write-back may take the pages while the copy goes on: it must not take what lies behind `size` for rubbish
        self.update(|s| s.wend = pos + n as u64);
        let w = self.rw.names.pages.write(self.ino, cx, st.size, pos, src, n);
        let mut early = false;
        self.update(|s| {
            s.wend = 0;
            early = core::mem::take(&mut s.early);
            if w > 0 { s.size = s.size.max(pos + w as u64); s.stamp = Some(kenv::realtime()); }
        });
        if early && w > 0 { self.write_again(pos.max(st.size), pos + w as u64); }
        if end > st.size && (w < 0 || (w as usize) < n) {
            // write-back may have taken what the copy could not finish
            let now = st.size.max(pos + w.max(0) as u64);
            self.update(|s| s.ahead = true);
            self.zero_tail(&mut self.d.wb.lock(), now)?;
        }
        if w < 0 { Err(Errno(-w as i32)) } else { Ok(w as usize) }
    }

    /// Blocks for a write of [b0, b1), unwritten where there were none, and the space their conversion needs. Up to `ahead` more
    /// behind them when there is room. Returns the block up to which it worked, above `b0`.
    fn reserve(&self, b0: u64, b1: u64, ahead: u64) -> core::result::Result<u64, i32> {
        let acc = self.d.state(self.ino).map_or((0, 0), |s| s.acc);
        let (to, all) = self.step(true, |xl, x| {
            let (m, e) = x.map_prefix(xl, self.ino, b0, b1 - b0, false);
            if m == 0 { return Err(e.unwrap_or(LogError::NoSpace)); }
            let to = b0 + m;
            let f = load_ro(xl, self.ino)?.0;
            x.set_aside(xl, self.ino, unready(&f, b0, to, acc))?;
            if ahead == 0 || to < b1 { return Ok((to, to)); }
            // more than was asked for: whatever goes wrong here is no error of the write
            let (m, _) = x.map_prefix(xl, self.ino, b1, ahead, false);
            if xl.is_shutdown() { return Err(LogError::Io); }
            let f = load_ro(xl, self.ino)?.0;
            let more = x.set_aside(xl, self.ino, unready(&f, b1, b1 + m, acc)).is_ok();
            Ok((to, if more { b1 + m } else { to }))
        })?;
        self.update(|s| {
            s.acc = if s.acc.0 <= b0 && b0 <= s.acc.1 { (s.acc.0, s.acc.1.max(all)) } else { (b0, all) };
            s.ahead |= ahead != 0 || all * BS > s.size;
        });
        Ok(to)
    }

    /// A store to page `pg` through a shared mapping is about to happen: its block must be there. No lock is held.
    pub(crate) fn mkwrite(&self, pg: u64) -> R<()> {
        let once = || {
            if let Some(f) = self.d.fork_get(self.ino) { if ready(&f, pg, pg + 1, (0, 0)) { return Ok(()); } }
            let acc = self.d.state(self.ino).map_or((0, 0), |s| s.acc);
            self.step(true, |xl, x| {
                // the size as it is in this hold: a truncate frees the blocks behind it in a later one
                let size = match self.d.state(self.ino) { Some(s) => s.size.max(s.wend), None => load_ro(xl, self.ino)?.1 };
                if pg >= blocks(size) { return Err(LogError::Invalid("EFAULT")); }
                let (m, e) = x.map_prefix(xl, self.ino, pg, 1, false);
                if m == 0 { return Err(e.unwrap_or(LogError::NoSpace)); }
                let f = load_ro(xl, self.ino)?.0;
                x.set_aside(xl, self.ino, unready(&f, pg, pg + 1, acc))
            })
        };
        match once() {
            Err(ENOSPC) if self.make_space() => once(),
            r => r,
        }.map_err(er)?;
        // the time of the store, for a file that nobody wrote to as well
        let _io = self.d.io(self.ino).lock();
        self.open_state()?;
        self.update(|s| s.stamp = Some(kenv::realtime()));
        Ok(())
    }

    // ── read ──

    pub(crate) fn read_run(&self, off: u64, buf: &mut [u8]) -> R<usize> {
        for round in 0..4 {
            // blocks keep changing hands: hold them still
            let _wb = (round == 3).then(|| self.d.wb.lock());
            let gen = self.d.gen.load(Ordering::Acquire);
            let f = self.fork(true).map_err(er)?;
            let size = match self.d.state(self.ino) { Some(s) => s.size.max(s.wend), None => self.m.iget(self.ino).map_err(er)?.d.size };
            let n = size.saturating_sub(off).min(buf.len() as u64) as usize;
            let r = self.read_blocks(&f, off, &mut buf[..n]);
            if self.d.gen.load(Ordering::Acquire) == gen { return r.map(|_| n); }
        }
        Err(fscore::EIO)
    }

    /// Whole blocks from `off` on (a page-cache fill starts at a page); the last one may be cut short.
    fn read_blocks(&self, f: &Fork, off: u64, buf: &mut [u8]) -> R<()> {
        if off % BS != 0 { return Err(fscore::EINVAL); }
        let mut done = 0usize;
        while done < buf.len() {
            let b = (off + done as u64) / BS;
            let left = (buf.len() - done) as u64;
            let e = f.lookup(b);
            let end = match e { Some(e) => e.end(), None => next_ext(f, b) };
            let n = (end - b).saturating_mul(BS).min(left) as usize;
            let part = &mut buf[done..done + n];
            match e {
                Some(e) if !e.unw => {
                    let byte = self.m.fs.sb.fsb_daddr(e.fsb + (b - e.off)) * 512;
                    // the device reads whole sectors, at least one
                    let whole = n / 512 * 512;
                    if whole != 0 { self.m.fs.dev().raw(byte, &mut part[..whole]).map_err(|_| fscore::EIO)?; }
                    if whole < n {
                        let mut s = [0u8; 512];
                        self.m.fs.dev().raw(byte + whole as u64, &mut s).map_err(|_| fscore::EIO)?;
                        part[whole..].copy_from_slice(&s[..n - whole]);
                    }
                }
                _ => part.fill(0),
            }
            done += n;
        }
        Ok(())
    }

    // ── write-back ──

    pub(crate) fn writepages(&self, pages: &[DirtyPage]) -> R<()> {
        if self.rw.state.is_shutdown() { return Err(fscore::EIO); }
        let mut b = self.d.wb.lock();
        let max = b.len() / BLOCK;
        let mut i = 0;
        while i < pages.len() {
            // Pages that left the cache while this call waited belong to a file that was removed or cut.
            let live = |p: &DirtyPage| self.rw.names.pages.still_dirty(self.ino, p.pgoff, p.frame_va);
            if !live(&pages[i]) { i += 1; continue; }
            let mut j = i + 1;
            while j < pages.len() && j - i < max && pages[j].pgoff == pages[j - 1].pgoff + 1 && live(&pages[j]) { j += 1; }
            // no memory: the pages stay dirty and come again
            self.write_run(&pages[i..j], &mut b).map_err(|e| if e == ENOMEM { fscore::EAGAIN } else { er(e) })?;
            i = j;
        }
        Ok(())
    }

    /// Adjacent pages, as many as fit into the bounce buffer. The caller holds `wb`.
    fn write_run(&self, run: &[DirtyPage], bounce: &mut [u8]) -> core::result::Result<(), i32> {
        let Some(last) = run.last().map(|p| (p.pgoff + 1) * BS) else { return Ok(()) };
        // the state before the copy: what is in the pages below its size is in the copy
        let seen = self.d.files.lock().get_mut(&self.ino).map(|s| { s.early |= s.wend > s.size && last > s.size; *s });
        let limit = match seen { Some(s) => s.size.max(s.wend), None => self.m.iget(self.ino)?.d.size };
        let run = &run[..run.iter().position(|p| p.pgoff >= blocks(limit)).unwrap_or(run.len())];
        let Some(first) = run.first() else { return Ok(()) };
        let (b0, b1) = (first.pgoff, first.pgoff + run.len() as u64);
        for (i, p) in run.iter().enumerate() {
            let d = &mut bounce[i * BLOCK..(i + 1) * BLOCK];
            // what a mapping stored behind the end does not go to the disk
            let n = limit.saturating_sub(p.pgoff * BS).min(BS) as usize;
            // SAFETY: the page cache keeps the frame pinned and mapped for the call; it is a whole page.
            d[..n].copy_from_slice(unsafe { core::slice::from_raw_parts(p.frame_va as *const u8, n) });
            d[n..].fill(0);
        }
        let mut f = self.fork(false)?;
        if f.next_hole(b0, b1).is_some() {
            // Does not happen: a block goes only together with its page, both under `wb`, and a store that was allowed before that
            // finds its page gone and asks again. Should it happen all the same, the data is not lost while there is space.
            #[cfg(feature = "host")]
            HOLES.fetch_add(1, Ordering::Relaxed);
            self.step(false, |xl, x| match x.map_prefix(xl, self.ino, b0, b1 - b0, false) {
                (m, e) if m < b1 - b0 => Err(e.unwrap_or(LogError::NoSpace)),
                _ => Ok(()),
            })?;
            f = self.fork(false)?;
        }
        #[cfg(feature = "host")]
        if broken(DATA_BREAK_CONVERT_FIRST) {
            let u: Vec<(u64, u64)> = (b0..b1).filter(|b| f.lookup(*b).is_some_and(|e| e.unw)).map(|b| (b, 1)).collect();
            self.step(false, |xl, x| { x.convert_size(xl, self.ino, &u, limit.min(b1 * BS), false)?; xl.log_force() })?;
            f = self.fork(false)?;
        }
        let mut unw: Vec<(u64, u64)> = Vec::new();
        let mut b = b0;
        while b < b1 {
            let e: Ext = f.lookup(b).ok_or(EIO)?;
            let to = e.end().min(b1);
            let part = &bounce[(b - b0) as usize * BLOCK..(to - b0) as usize * BLOCK];
            self.rw.write_data(self.m.fs.sb.fsb_daddr(e.fsb + (b - e.off)) * 512, part)?;
            if e.unw {
                unw.try_reserve(1).map_err(|_| ENOMEM)?;
                unw.push((b, to - b));
            }
            b = to;
        }
        let size = seen.map_or(0, |s| s.size.min(b1 * BS));
        if unw.is_empty() && !self.d.state(self.ino).is_some_and(|s| size > s.disk) { return Ok(()); }
        self.step(false, |xl, x| {
            let st = self.d.state(self.ino);
            let want = st.map_or(0, |s| s.size.min(size));
            let stamp = st.and_then(|s| s.stamp);
            if let Some(t) = stamp { x.now = t; }
            x.convert_size(xl, self.ino, &unw, want, stamp.is_some())?;
            self.update(|s| { s.disk = s.disk.max(want); if s.stamp == stamp { s.stamp = None; } });
            x.aside_converted(xl, self.ino, unw.iter().map(|r| r.1).sum())
        })
    }

    /// Log the times as they are in memory, and the size as far as the data is there. After a write-back of the file that covers all
    /// that was in it before.
    pub(crate) fn settle(&self, datasync: bool) -> R<()> {
        let due = |s: &FileSt| self.loggable(s) > s.disk || (s.stamp.is_some() && !datasync);
        if !self.d.state(self.ino).is_some_and(|s| due(&s)) { return Ok(()); }
        self.step(false, |xl, x| {
            let Some(s) = self.d.state(self.ino).filter(due) else { return Ok(()) };
            if let Some(t) = s.stamp { x.now = t; }
            let want = self.loggable(&s);
            x.convert_size(xl, self.ino, &[], want, s.stamp.is_some())?;
            self.update(|n| { n.disk = n.disk.max(want); if n.stamp == s.stamp { n.stamp = None; } });
            Ok(())
        }).map_err(er)
    }

    /// The file is not open any more: log what is left, give back the blocks behind the end, forget the state. Does nothing while
    /// pages wait to be written or a mapping holds the file; the flusher asks again.
    pub(crate) fn finish(&self) -> R<()> {
        if self.d.state(self.ino).is_none() || !self.quiet() { return Ok(()); }
        let _io = self.d.io(self.ino).lock();
        self.settle(false)?;
        let Some(s) = self.d.state(self.ino) else { return Ok(()) };
        if s.ahead {
            let _wb = self.d.wb.lock();
            let keep = self.m.iget(self.ino).map_err(er)?.d.flags & (DIFLAG_PREALLOC | DIFLAG_APPEND) != 0;
            let first = blocks(s.size);
            if !keep && self.fork(false).map_err(er)?.exts.last().is_some_and(|e| e.end() > first) {
                self.step_away(|xl, x| x.unmap_blocks(xl, self.ino, first, ALL)).map_err(er)?;
            }
            self.update(|s| { s.ahead = false; s.acc = (0, 0); });
        }
        if !self.quiet() || self.rw.names.is_open(self.ino) { return Ok(()); }
        self.step(false, |xl, x| {
            let mut g = self.d.files.lock();
            if g.get(&self.ino).is_some_and(|s| s.size == s.disk && s.stamp.is_none() && s.wend == 0) { g.remove(&self.ino); }
            self.d.any.store(g.len(), Ordering::Release);
            drop(g);
            x.aside_drop(xl, self.ino)
        }).map_err(er)
    }

    // ── size and space ──

    pub(crate) fn truncate(&self, new: u64) -> R<()> {
        if new > MAX_FILE_SIZE { return Err(fscore::errno::EFBIG); }
        let _io = self.d.io(self.ino).lock();
        let mut wb = self.d.wb.lock();
        let old = self.open_state()?.size;
        if new >= old {
            if new > old { self.clear_behind(&mut wb, old, new)?; }
            if new > old { self.grow(new); }
            self.update(|s| s.stamp = Some(kenv::realtime()));
            self.rw.names.pages.resize(self.ino, old, new);
            return Ok(());
        }
        // the zeros first: with the new size in the log the old bytes must be gone
        self.zero_tail(&mut wb, new)?;
        self.step(false, |xl, x| {
            let disk = self.d.state(self.ino).map_or(new, |s| s.disk).min(new);
            x.set_size_down(xl, self.ino, disk)?;
            self.update(|s| *s = FileSt { size: new, disk, wend: 0, early: false, zeros: (s.zeros.0.min(new), s.zeros.1.min(new)), stamp: None, acc: (0, 0), ahead: true });
            Ok(())
        }).map_err(er)?;
        self.rw.names.pages.resize(self.ino, old, new);
        // From here on the file is as asked for. Blocks that stay behind the end are given back at its close.
        let _ = self.step_away(|xl, x| x.unmap_blocks(xl, self.ino, blocks(new), ALL));
        Ok(())
    }

    /// Zeros in [from, to), a part of one block, through the page cache. The caller holds `io`.
    fn zero_part(&self, from: u64, to: u64) -> R<()> {
        static ZEROS: [u8; BLOCK] = [0; BLOCK];
        let to = to.min(self.open_state()?.size);
        if from >= to || self.fork(true).map_err(er)?.lookup(from / BS).is_none() { return Ok(()); }
        let n = (to - from) as usize;
        if self.write_chunk(from, ZEROS.as_ptr(), n, &Cx::root())? < n { return Err(fscore::EIO); }
        Ok(())
    }

    pub(crate) fn fallocate(&self, mode: u32, off: u64, len: u64) -> R<()> {
        let keep = mode & FALLOC_KEEP_SIZE != 0;
        let (punch, zero) = match mode & !FALLOC_KEEP_SIZE {
            0 => (false, false),
            FALLOC_PUNCH_HOLE if keep => (true, false),
            FALLOC_ZERO_RANGE => (false, true),
            _ => return Err(fscore::errno::EOPNOTSUPP),
        };
        if len == 0 { return Err(fscore::EINVAL); }
        let end = off.checked_add(len).filter(|e| *e <= MAX_FILE_SIZE).ok_or(fscore::errno::EFBIG)?;
        let _io = self.d.io(self.ino).lock();
        self.open_state()?;
        // whole blocks inside the range
        let (w0, w1) = (blocks(off), end / BS);
        if punch || zero {
            if w0 > w1 { self.zero_part(off, end)?; } else {
                self.zero_part(off, w0 * BS)?;
                self.zero_part(w1 * BS, end)?;
            }
        }
        if w0 < w1 && (punch || zero) {
            let _wb = self.d.wb.lock();
            let r = self.step_away(|xl, x| if punch { x.unmap_blocks(xl, self.ino, w0, w1 - w0) } else { x.unwrite(xl, self.ino, w0, w1) });
            // The pages after the blocks: a reader in between must not bring the old bytes back. After an error too, a part is done.
            self.rw.names.pages.drop_range(self.ino, w0, w1 - 1);
            self.update(|s| { s.acc = (0, 0); s.stamp = Some(kenv::realtime()); });
            self.rest_is_zeros();
            r.map_err(er)?;
        }
        if punch { self.update(|s| s.stamp = Some(kenv::realtime())); return Ok(()); }
        let (mut b, b1) = (off / BS, blocks(end));
        let mut tried = false;
        while b < b1 {
            let n = (b1 - b).min(FALLOC_STEP);
            let r = self.step(true, |xl, x| match x.map_prefix(xl, self.ino, b, n, !zero) {
                (m, e) if m < n => Err(e.unwrap_or(LogError::NoSpace)),
                _ => Ok(()),
            });
            match r {
                Ok(()) => b += n,
                Err(ENOSPC) if !tried && self.make_space() => tried = true,
                // what was mapped stays, as on Linux; past the end only until the close
                Err(e) => { self.update(|s| s.ahead = true); return Err(er(e)); }
            }
            if b < b1 && kenv::killed() { return Err(fscore::errno::EINTR); }
        }
        let old = self.open_state()?.size;
        if !keep && end > old {
            let mut wb = self.d.wb.lock();
            self.clear_behind(&mut wb, old, end)?;
            self.grow(end);
            self.rw.names.pages.resize(self.ino, old, end);
        }
        self.update(|s| s.stamp = Some(kenv::realtime()));
        Ok(())
    }

    /// SEEK_DATA (`whence` 3) and SEEK_HOLE (4). Unwritten blocks with dirty pages count as data: what is unwritten and what is a
    /// hole is told apart by the blocks alone.
    pub(crate) fn seek(&self, off: u64, hole: bool, size: u64) -> R<u64> {
        if off >= size { return Err(fscore::errno::ENXIO); }
        let f = self.fork(true).map_err(er)?;
        let b = off / BS;
        let at = if hole { f.next_hole(b, blocks(size)).map_or(size, |h| h.0 * BS) } else if f.lookup(b).is_some() { off } else { next_ext(&f, b).saturating_mul(BS) };
        if !hole && at >= size { return Err(fscore::errno::ENXIO); }
        Ok(at.clamp(off, size))
    }
}

/// Every file with something left in memory: log it, and let go of those that nobody has open. The first error.
/// `all`: also of open ones the size and the times (sync); else only what is closed (the periodic flusher).
pub(crate) fn settle_all(m: &XMount, rw: &Rw, all: bool) -> R<()> {
    let Some(d) = &rw.data else { return Ok(()) };
    let (mut from, mut r) = (0, Ok(()));
    loop {
        let Some(ino) = d.files.lock().range(from..).next().map(|x| *x.0) else { return r };
        from = ino + 1;
        let f = File { m, rw, d, ino };
        if all || f.quiet() { r = r.and(f.settle(false)); }
        if !rw.names.is_open(ino) { r = r.and(f.finish()); }
    }
}
