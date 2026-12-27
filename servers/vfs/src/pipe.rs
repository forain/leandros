//! Pipe rings: the buffers behind pipe(2) and named FIFOs, with the calls splice(2) and tee(2) use.
//!
//! **Names.** Rings are used again by later pipes, so everything outside `RINGS` names a pipe by its [`RingId`]: the ring's
//! number and the generation it had. An open descriptor keeps its pipe. A call holds no reference (a killed thread
//! could not give it back); it has the id, and [`lock`] finds no ring under it once the pipe is gone.
//! What a call registers with a pipe and then waits with, reserved space or a FIFO's end, its thread has noted ([`Kept`]).
//!
//! **Locks.** Every ring has its own spin lock ([`lock`]), a leaf except for tee and splice between two pipes, which lock
//! the two in index order. `RINGS` hands rings out and knows the named FIFOs; it is taken before a ring's lock, never
//! after. Pollers are woken after the ring's lock is released.
//!
//! **User memory** is copied with the ring's lock held, but only as far as its pages are present
//! (`copy_raw_nofault`): bringing a page in can read a file and sleep. Bytes count only once the whole piece is copied,
//! so when the copy ends short nothing has happened yet: the lock is dropped, the pages are brought in, and it starts
//! again ([`read`], [`write`]). Linux did the same (`iov_iter_fault_in` and an atomic copy) before its pipe lock could
//! sleep; a lock that sleeps would stay locked here if its holder is killed while it waits for a page. If the pages keep
//! going away, the bytes take the way through a small buffer on the stack.
use super::*;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
use sched::lockwatch::{TrackedGuard, TrackedMutex, L_PIPE_RINGS};

/// Capacity of one pipe's ring. Linux's default is 65536; 16K is the
/// compromise that keeps the static pool affordable (MAX_PIPES * this) while
/// being large enough for the buffers real programs assume. It matters more
/// now that a full ring blocks the writer instead of failing the write: brush
/// stages here-documents by writing the whole body into a pipe *before*
/// anything reads it, so a body larger than one ring would deadlock rather
/// than merely error. See the F_SETPIPE_SZ arm in handle_fcntl, which refuses
/// requests above this so that case fails cleanly instead of wedging.
pub const PIPE_RING_SIZE: usize = 16384;
/// Most bytes one pipe read() delivers; callers (kernel prefault) clamp to it.
pub const PIPE_READ_MAX: usize = 4096;
/// POSIX PIPE_BUF: a write of at most this many bytes is atomic — it is
/// either written whole or (blocking fd) waits / (O_NONBLOCK) fails EAGAIN,
/// never interleaved with another writer's bytes. Also the POLLOUT threshold:
/// the write end is writable when at least PIPE_BUF bytes are free (Linux).
pub const PIPE_BUF: usize = 4096;
// The full COSMIC desktop session spawns ~14 long-lived components via
// cosmic-session/launch_pad, each holding 3 stdio pipes (stdin/stdout/stderr)
// for its whole lifetime so launch_pad can stream on_stdout/on_stderr — plus
// dbus-run-session/busd and transient restart overlap. At MAX_PIPES=16 the pool
// exhausted after ~5 spawns and every later component (cosmic-bg, -osd,
// -workspaces, -launcher, and the panel's own children) failed with ENFILE
// (-23), triggering a restart storm that corrupted already-connected clients.
// 128 pipes (2 MiB static, trivial on the 2 GiB guest) covers the whole session
// simultaneously with generous headroom. PIPE_RING_SIZE stays 16 KiB — here-doc
// staging and the F_SETPIPE_SZ cap depend on it (see the note above).
//
// 128 -> grown on demand (lane fdmax): a build (make -j, cargo) or a process
// holding hundreds of pipes ran the static 128 dry with ENFILE. The table now
// grows `CHUNK` rings at a time, and a ring's 16 KiB buffer exists only while the
// pipe has an end open, so the cost is the pipes in use. The cap bounds
// what a runaway pipe() loop can pin: 16384 live pipes is 256 MiB of buffers.
pub(super) const MAX_PIPES:      usize = 1 << 17; // lane taskmax (was 16384)

/// A ring's memory. It is not cleared when a pipe gets it (Linux doesn't either): only the `count` bytes from `read_pos` on
/// were written by this pipe, and nothing else may be read ([`PipeRing::peek`]).
#[derive(Default)]
pub(super) struct RingBuf {
    mem: alloc::vec::Vec<core::mem::MaybeUninit<u8>>,
    /// `mem` counts for the cgroup of whoever made the pipe.
    _by: mm::memcg::Owned,
}
impl RingBuf { const NONE: RingBuf = RingBuf { mem: alloc::vec::Vec::new(), _by: mm::memcg::Owned::NONE }; }

pub(super) struct PipeRing {
    /// PIPE_RING_SIZE bytes while the pipe has an end open; empty otherwise.
    buf:                    RingBuf,
    pub(super) read_pos:    usize,
    pub(super) write_pos:   usize,
    pub(super) count:       usize,
    // Reference counts of open read / write endpoints, not booleans: a pipe end
    // can be held by more than one fd (via dup/dup2 or inherited across fork), so
    // EOF/EPIPE/POLLHUP must only fire once the LAST fd on that end is closed.
    pub(super) readers:     u32,
    pub(super) writers:     u32,
    /// Monotonic event counter, bumped on every state change that can newly
    /// assert readiness (data written, data read → write-end space freed,
    /// last writer closed → EOF/HUP, last reader closed → EPIPE/ERR). The
    /// epoll layer emulates edge-triggered (EPOLLET) delivery by remembering
    /// the seq it last reported for an interest and re-firing only when the
    /// seq advances — so a pipe stuck hung up for good (POLLHUP)
    /// can't pin tokio's reactor in a level-triggered epoll spin, and
    /// a self-pipe byte written between two epoll_waits is never lost.
    pub(super) seq:         u64,
    /// Bytes promised to splice(2)s that are reading their source right now
    /// ([`pipe_reserve`]): free space no other writer may take, so every
    /// byte such a splice consumed from a socket or console has room here.
    pub(super) reserved:    usize,
    /// A splice(2) has copied the bytes at the front and is writing them where they go ([`pipe_take`]): until it knows how
    /// many went, nobody else reads. 0: no; [`TAKING`], or [`AWAITED`] when a reader was told to wait for it.
    taking:      u8,
    /// In use: handed out by `RINGS` and not given back yet.
    live:        bool,
    /// Moves when the ring is given back. No pipe gets the ring after 2^32 of them: a generation never comes back.
    gen:         u32,
    /// Non-zero while this ring is a named FIFO (key: mount port, inode); 0 for an anonymous pipe.
    /// Cleared with the last end, so a ring slot reused by pipe(2) never answers a FIFO open.
    pub(super) fifo:        u64,
    /// Mount port of the FIFO (with `fifo`: the ring's identity).
    pub(super) fifo_port:   u32,
    /// Opens of this named FIFO so far, per end (Linux `r_counter` / `w_counter`): a blocking open
    /// waits until the counter of the opposite end moves or that end is held.
    pub(super) r_opens:     u32,
    pub(super) w_opens:     u32,
    /// Absolute path the named FIFO was first opened through (NUL-terminated); empty for an anonymous pipe.
    pub(super) fifo_path:   alloc::vec::Vec<u8>,
    /// The user the ring counts for in [`Rings::users`], from [`Rings::take`] until [`give_back`].
    payer:       u32,
    /// Owner, group and permission bits. A pipe's own (its creator, 0600, changed by fchown and fchmod); for a FIFO those of
    /// its inode at the last open, asked only once the inode is gone.
    pub(super) meta: xattr::FileMeta,
}

/// Until a FIFO's open has set its inode's.
const OWNERLESS: xattr::FileMeta = xattr::FileMeta { mode: 0o600, uid: 0, gid: 0 };

/// One user holds a quarter of the pipes, and their buffers an eighth of RAM (Linux `pipe-user-pages-hard`, by real user
/// too); the last eighth of the table is for privileged tasks.
fn pipe_limits() -> sched::share::Limits {
    let ram = mm::buddy::total_pages() / 8 / (PIPE_RING_SIZE / 4096);
    sched::share::Limits { max: MAX_PIPES, reserve: MAX_PIPES / 8, share: ram.clamp(1024, MAX_PIPES / 4) }
}

impl PipeRing {
    const fn new() -> Self {
        Self {
            buf: RingBuf::NONE,
            read_pos: 0, write_pos: 0, count: 0,
            readers: 0, writers: 0,
            seq: 0,
            reserved: 0, taking: 0, live: false, gen: 0,
            fifo: 0, fifo_port: 0, r_opens: 0, w_opens: 0, fifo_path: alloc::vec::Vec::new(),
            payer: 0,
            meta: OWNERLESS,
        }
    }

    /// A splice has the front of the pipe: a reader (or poller of the read end) waits until that is over.
    pub(super) fn busy(&mut self) -> bool {
        if self.taking != 0 { self.taking = AWAITED; }
        self.taking != 0
    }
    /// The readiness of the read end, opened at `wsnap`. As on Linux the end of input is EPOLLHUP alone: a program that reads
    /// while there is EPOLLIN, and ends at EPOLLHUP without it, would never end.
    pub(super) fn read_events(&mut self, wsnap: u32) -> u32 {
        if self.busy() { return 0; }
        (if self.count > 0 { POLLIN } else { 0 }) | if self.hup(wsnap) { POLLHUP } else { 0 }
    }

    /// True when a read on an empty ring returns EOF: no writer (Linux `pipe_read`; a non-blocking reader
    /// of a never-written FIFO reads 0 too).
    pub(super) fn no_writer(&self) -> bool { self.writers == 0 }

    /// POLLHUP for a read end opened when the ring's writer-open counter was `wsnap` (Linux `f_version`
    /// vs `w_counter`): a writerless FIFO is hung up only once a writer has come since THIS open.
    pub(super) fn hup(&self, wsnap: u32) -> bool { self.writers == 0 && (self.fifo == 0 || self.w_opens != wsnap) }

    /// Space a writer may fill now: the ring minus its bytes and minus the
    /// space splices have reserved.
    pub(super) fn free(&self) -> usize {
        PIPE_RING_SIZE.saturating_sub(self.count + self.reserved)
    }

    /// Copy the first `n` bytes (`n <= count`) out, without taking them from the ring. False: a page of `dst` is not
    /// there, or it is no memory of the caller's.
    fn peek(&self, dst: *mut u8, n: usize) -> bool {
        let first = n.min(PIPE_RING_SIZE - self.read_pos);
        // SAFETY: both pieces lie in `buf` (PIPE_RING_SIZE bytes while the ring has an end). The system call
        // checked that `dst` is user memory; the copy survives a fault in it.
        unsafe {
            sched::uaccess::copy_raw_nofault(dst, self.buf.mem.as_ptr().cast::<u8>().add(self.read_pos), first) == 0
                && sched::uaccess::copy_raw_nofault(dst.wrapping_add(first), self.buf.mem.as_ptr().cast(), n - first) == 0
        }
    }
    /// Take `n` bytes from the front.
    fn consume(&mut self, n: usize) {
        self.read_pos = (self.read_pos + n) % PIPE_RING_SIZE;
        self.count -= n;
        // Freed space is a new POLLOUT edge for the write end: an edge-triggered epoll writer sees it by this.
        if n > 0 { self.seq = self.seq.wrapping_add(1); }
    }
    /// Copy `n` bytes behind the last one, into space that is free, without adding them yet. False as in [`peek`](Self::peek).
    fn fill(&mut self, src: *const u8, n: usize) -> bool {
        let first = n.min(PIPE_RING_SIZE - self.write_pos);
        // SAFETY: as in `peek`.
        unsafe {
            sched::uaccess::copy_raw_nofault(self.buf.mem.as_mut_ptr().cast::<u8>().add(self.write_pos), src, first) == 0
                && sched::uaccess::copy_raw_nofault(self.buf.mem.as_mut_ptr().cast(), src.wrapping_add(first), n - first) == 0
        }
    }
    /// The `n` bytes [`fill`](Self::fill) copied are in the pipe now.
    fn append(&mut self, n: usize) {
        self.write_pos = (self.write_pos + n) % PIPE_RING_SIZE;
        self.count += n;
        if n > 0 { self.seq = self.seq.wrapping_add(1); }
    }

    /// A ring from `RINGS` begins its life as a pipe.
    fn begin(&mut self, buf: RingBuf, payer: u32, meta: xattr::FileMeta) {
        self.buf = buf;
        self.payer = payer;
        self.meta = meta;
        self.live = true;
        LIVE.fetch_add(1, Relaxed);
    }
    /// With no end left, unread bytes and the buffer go (into `trash`, for the caller to free after the lock). Some:
    /// the ring itself is unused too, so the caller must [`give_back`] it with this, and is not killed before it has. A
    /// splice's reservation keeps it a little longer.
    fn settle(&mut self, trash: &mut (RingBuf, alloc::vec::Vec<u8>)) -> Option<Ended> {
        if !self.live || self.readers != 0 || self.writers != 0 { return None; }
        self.read_pos = 0;
        self.write_pos = 0;
        self.count = 0;
        self.taking = 0;
        self.fifo = 0;
        self.r_opens = 0;
        self.w_opens = 0;
        let (b, p) = (core::mem::take(&mut self.buf), core::mem::take(&mut self.fifo_path));
        if b.mem.capacity() != 0 { trash.0 = b; }
        if p.capacity() != 0 { trash.1 = p; }
        if self.reserved != 0 { return None; }
        self.live = false;
        sched::ksync::must_finish_begin();
        self.gen = self.gen.wrapping_add(1);
        LIVE.fetch_sub(1, Relaxed);
        Some(Ended { payer: self.payer })
    }
}

/// What [`give_back`] must know of a ring that [`PipeRing::settle`] ended: who it counted for.
#[must_use]
struct Ended { payer: u32 }

// ── The table of rings ────────────────────────────────────────────────────────

/// Own cache lines: two busy pipes next to each other do not slow each other down.
#[repr(align(64))]
struct PipeLock(TrackedMutex<PipeRing>);
/// `PipeRing::taking`.
const TAKING: u8 = 1;
const AWAITED: u8 = 2;
type RingGuard = TrackedGuard<'static, PipeRing>;

/// Rings are made this many at a time and never freed, so a ring's address holds for ever.
const CHUNK: usize = 64;
static CHUNKS: [AtomicPtr<PipeLock>; MAX_PIPES / CHUNK] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_PIPES / CHUNK];
/// Pipes and FIFOs that have an end open (or a splice under way).
static LIVE: AtomicUsize = AtomicUsize::new(0);
pub(super) fn live() -> usize { LIVE.load(Relaxed) }

struct Rings {
    /// Rings nobody uses. Its capacity covers every ring made, so giving one back never allocates.
    unused: alloc::vec::Vec<u32>,
    made: usize,
    /// Named FIFOs: mount port, key, ring. An entry may outlive the FIFO for a moment: the ring's own fields decide.
    fifos: alloc::vec::Vec<(u32, u64, u32)>,
    /// How many rings each user has.
    users: sched::share::Shares,
}
static RINGS: Mutex<Rings> = Mutex::new(Rings { unused: alloc::vec::Vec::new(), made: 0, fifos: alloc::vec::Vec::new(),
    users: sched::share::Shares::new() });

impl Rings {
    /// A ring for `payer`, counted for it. Ok(None): more must be made first ([`grow`]).
    fn take(&mut self, payer: sched::share::Payer) -> Result<Option<u32>, sched::share::Refused> {
        pipe_limits().check(payer, self.users.of(payer.uid), self.users.total())?;
        let Some(i) = self.unused.pop() else { return Ok(None) };
        if !self.users.add(payer.uid) {
            self.unused.push(i);
            return Err(sched::share::Refused::Full);
        }
        Ok(Some(i))
    }
}

/// ENFILE, and a line in the log when it was the table and not the user's share.
pub(super) fn no_pipe(e: sched::share::Refused) -> i32 {
    if e == sched::share::Refused::Full { report_pool_full("pipe", MAX_PIPES); }
    -23
}

/// A pipe: the number of its ring, and the generation the ring has while it is this pipe's.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RingId { idx: u32, gen: u32 }
impl RingId {
    /// The ring's number: for names and wake keys, no way to a ring.
    #[inline]
    pub fn index(self) -> usize { self.idx as usize }
    pub fn to_bits(self) -> u64 { (self.gen as u64) << 32 | self.idx as u64 }
    pub(super) fn from_bits(b: u64) -> RingId { RingId { idx: b as u32, gen: (b >> 32) as u32 } }
}

/// The locked ring of pipe `id`. None: every end of it was closed, and the ring may be another pipe's by now.
#[inline]
#[track_caller]
pub(super) fn lock(id: RingId) -> Option<RingGuard> {
    let r = ring(id.index()).lock();
    if r.gen == id.gen { Some(r) } else { None }
}
/// [`lock`] with the lock of a ring of a lower number held.
#[inline]
#[track_caller]
fn lock_second(id: RingId) -> Option<RingGuard> {
    let r = ring(id.index()).lock_nested();
    if r.gen == id.gen { Some(r) } else { None }
}
/// [`lock`] for a report: None also when the ring is locked.
pub(super) fn try_lock(id: RingId) -> Option<RingGuard> { ring(id.index()).try_lock().filter(|r| r.gen == id.gen) }

/// Ring `i`, a number that `RINGS` handed out.
#[inline]
fn ring(i: usize) -> &'static TrackedMutex<PipeRing> {
    let c = CHUNKS[i / CHUNK].load(Acquire);
    assert!(!c.is_null());
    // SAFETY: a chunk that is published holds CHUNK rings and is never freed.
    unsafe { &(*c.add(i % CHUNK)).0 }
}

/// Make another chunk of rings, unless there are more than `seen` by now. False: the limit, or no memory.
fn grow(seen: usize) -> bool {
    if seen >= MAX_PIPES { return false; }
    let mut chunk: alloc::vec::Vec<PipeLock> = alloc::vec::Vec::new();
    let mut unused: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    if chunk.try_reserve_exact(CHUNK).is_err() || unused.try_reserve_exact(seen + CHUNK).is_err() { return false; }
    chunk.extend((0..CHUNK).map(|_| PipeLock(TrackedMutex::new(L_PIPE_RINGS, PipeRing::new()))));
    let mut t = RINGS.lock();
    if t.made != seen { return true; }
    unused.extend_from_slice(&t.unused);
    unused.extend((seen..seen + CHUNK).rev().map(|i| i as u32));
    core::mem::swap(&mut t.unused, &mut unused);
    CHUNKS[seen / CHUNK].store(chunk.leak().as_mut_ptr(), Release);
    t.made += CHUNK;
    drop(t); // before the old list is freed
    true
}

/// A ring for pipe(2) with one end of each kind; `meta`: its owner and mode. Err: the user's share, the limit, or no memory.
pub(super) fn new_pipe(buf: RingBuf, payer: sched::share::Payer, meta: xattr::FileMeta) -> Result<RingId, sched::share::Refused> {
    let i = loop {
        let seen = {
            let mut t = RINGS.lock();
            if let Some(i) = t.take(payer)? { break i; }
            t.made
        };
        if !grow(seen) { return Err(sched::share::Refused::Full); }
    };
    let mut r = ring(i as usize).lock();
    r.begin(buf, payer.uid, meta);
    r.readers = 1;
    r.writers = 1;
    Ok(RingId { idx: i, gen: r.gen })
}

/// The ring of `id`, which [`PipeRing::settle`] ended, can be used again. Not with its lock held.
fn give_back(id: RingId, end: Ended) {
    let mut t = RINGS.lock();
    t.users.sub(end.payer);
    if let Some(p) = t.fifos.iter().position(|f| f.2 == id.idx) { t.fifos.swap_remove(p); }
    if id.gen != u32::MAX { t.unused.push(id.idx); } // else the generations are used up
    drop(t);
    sched::ksync::must_finish_end();
}

/// The locked ring of the named FIFO (`port`, `key`); made when there is none, or ENXIO if not `make`. The caller
/// registers its end before it lets the lock go. A new one counts for `payer`.
pub(super) fn fifo_ring(port: u32, key: u64, path: &[u8], make: bool, payer: sched::share::Payer) -> Result<(RingId, RingGuard), i32> {
    let mut new: Option<(RingBuf, alloc::vec::Vec<u8>)> = None;
    loop {
        let mut t = RINGS.lock();
        for f in t.fifos.iter() {
            if (f.0, f.1) != (port, key) { continue; }
            let r = ring(f.2 as usize).lock();
            if r.fifo == key && r.fifo_port == port { return Ok((RingId { idx: f.2, gen: r.gen }, r)); }
        }
        if !make { return Err(-6); }
        // What a new ring needs is allocated with the lock dropped; the FIFO may have come meanwhile.
        if new.is_none() {
            drop(t);
            let buf = new_buf().ok_or(-23)?;
            let mut fp = alloc::vec::Vec::new();
            if fp.try_reserve_exact(path.len() + 1).is_ok() { fp.extend_from_slice(path); fp.push(0); }
            new = Some((buf, fp));
            continue;
        }
        if t.fifos.try_reserve(1).is_err() { return Err(-23); }
        let i = match t.take(payer) {
            Ok(Some(i)) => i,
            Ok(None) => {
                let seen = t.made;
                drop(t);
                if !grow(seen) { return Err(no_pipe(sched::share::Refused::Full)); }
                continue;
            }
            Err(e) => { drop(t); return Err(no_pipe(e)); }
        };
        let (buf, fp) = new.take().unwrap_or_default();
        let mut r = ring(i as usize).lock();
        r.begin(buf, payer.uid, OWNERLESS);
        r.fifo = key;
        r.fifo_port = port;
        r.fifo_path = fp;
        t.fifos.push((port, key, i));
        return Ok((RingId { idx: i, gen: r.gen }, r));
    }
}
/// Is the named FIFO open anywhere?
pub(super) fn fifo_in_use(port: u32, key: u64) -> bool {
    let t = RINGS.lock();
    t.fifos.iter().any(|f| (f.0, f.1) == (port, key) && { let r = ring(f.2 as usize).lock(); r.fifo == key && r.fifo_port == port })
}

/// Which pipe a ring is, and what its inode says: (FIFO key, its mount, (mode, owner, group)).
type RingIdent = (u64, u32, (u16, u32, u32));
/// None: the pipe is gone.
pub(super) fn ring_ident(id: RingId) -> Option<RingIdent> {
    let r = lock(id)?;
    Some((r.fifo, r.fifo_port, (r.meta.mode, r.meta.uid, r.meta.gid)))
}
/// Owner, group and mode for fstat.
pub(super) fn meta(id: RingId) -> xattr::FileMeta { lock(id).map_or(OWNERLESS, |r| r.meta) }

/// fchmod (`Ok`) or fchown (`Err`, `u32::MAX` leaves the owner or the group) of the open pipe or FIFO `ring`. A FIFO's inode is
/// changed, whatever name it has now; a pipe, or a FIFO that is gone from its file system, has its owner and mode in the ring.
pub(super) fn ring_change(pid: u32, ring: RingId, to: Result<u32, (u32, u32)>) -> Message {
    let Some((fifo, port, _)) = ring_ident(ring) else { return err_reply(-9) };
    let cred = cred_of(pid);
    if fifo != 0 {
        let id = fifo & !(1 << 63);
        let done = if port == TMPFS_SB {
            let mut tmp = TMP_FILES.lock();
            let i = tmp.iter().position(|e| e.in_use() && e.is_fifo && e.serial == id);
            i.map(|i| {
                let r = match to { Ok(mode) => tmp_chmod(&mut tmp, i, &cred, mode), Err((u, g)) => apply_chown(&mut tmp, i, &cred, u, g) };
                (reply_val(&r), Some(tmp_meta(&tmp[i])))
            })
        } else {
            fscore::serve::get(port).and_then(|sv| Some((sv.fifo_change(&FSCORE_HOST, id, pid, to)?, sv.fifo_meta(&FSCORE_HOST, id))))
        };
        if let Some((r, now)) = done {
            if let (Some(now), Some(mut r)) = (now, lock(ring)) { r.meta = now; }
            return make_reply(r);
        }
    }
    let Some(mut r) = lock(ring) else { return err_reply(-9) };
    let m = &mut r.meta;
    match to {
        Ok(mode) => {
            if cred.euid != m.uid && !cred.cap_inode(xattr::CAP_FOWNER, m.uid, m.gid) { return err_reply(-1); } // EPERM
            m.mode = m.mode & !0o7777 | xattr::chmod_filter_mode_c(&cred, m, mode) as u16 & 0o7777;
        }
        Err((uid, gid)) => {
            if !chown_ok(&cred, m.uid, m.gid, uid, gid) { return err_reply(-1); } // EPERM
            if uid != u32::MAX { m.uid = uid; }
            if gid != u32::MAX { m.gid = gid; }
            m.mode &= if m.mode & 0o2010 == 0o2010 { !0o6000 } else { !0o4000 };
        }
    }
    ok_reply()
}

/// May `pid` open the pipe or FIFO `who` with the rights `want`? A FIFO is asked by its inode, with the mode and ACL it has now.
pub(super) fn ring_may(pid: u32, who: &RingIdent, want: u8) -> bool {
    let (fifo, port, (mode, uid, gid)) = *who;
    let cred = cred_of(pid);
    if fifo != 0 {
        let id = fifo & !(1 << 63);
        if port == TMPFS_SB {
            let tmp = TMP_FILES.lock();
            let i = tmp.iter().position(|e| e.in_use() && e.is_fifo && e.serial == id);
            if let Some(i) = i { return tmp_may(&tmp, i, &cred, want); }
        } else if let Some(ok) = fscore::serve::get(port).and_then(|sv| sv.fifo_may(&FSCORE_HOST, id, want, pid)) {
            return ok;
        }
    }
    xattr::may_access(&xattr::FileMeta { mode, uid, gid }, &cred, None, want)
}

/// The buffer of a new ring; allocated with no lock held.
pub(super) fn new_buf() -> Option<RingBuf> {
    let _by = sched::oom::kernel_charge(mm::memcg::KMEM, PIPE_RING_SIZE / 4096)?;
    let mut mem = alloc::vec::Vec::new();
    mem.try_reserve_exact(PIPE_RING_SIZE).ok()?;
    // SAFETY: the memory is there, and `MaybeUninit` bytes need no value.
    unsafe { mem.set_len(PIPE_RING_SIZE); }
    Some(RingBuf { mem, _by })
}

/// Drop one reference to a pipe endpoint (a close, or a dup2 that overwrites an
/// already-open fd). Saturating so a stray double-close can never underflow.
/// When the last endpoint on BOTH sides is gone, the ring ends and is given back.
pub(super) fn pipe_drop_ref(i: RingId, is_write: bool, rdwr: bool) { drop_end(i, is_write, rdwr, sched::wake_poll_key) }
fn drop_end(i: RingId, is_write: bool, rdwr: bool, wake: fn(u64)) {
    let mut trash = Default::default();
    let (w_edge, r_edge, gone) = {
        let Some(mut r) = lock(i) else { return };
        if is_write { r.writers = r.writers.saturating_sub(1); }
        else        { r.readers = r.readers.saturating_sub(1); }
        // An O_RDWR FIFO description also holds a writer reference: it goes with the descriptor's own close.
        if rdwr { r.writers = r.writers.saturating_sub(1); }
        // The last writer or reader going away is a new pollable edge (EOF/HUP on
        // the read end, EPIPE/ERR on the write end) -- advance the seq so epoll
        // re-fires it once, edge-triggered.
        let w_edge = (is_write || rdwr) && r.writers == 0;
        let r_edge = !is_write && r.readers == 0;
        if w_edge || r_edge { r.seq = r.seq.wrapping_add(1); }
        (w_edge, r_edge, r.settle(&mut trash))
    };
    // A level change too: the read end becomes readable-at-EOF, the write end
    // POLLERR. The ring's lock is released first (lock order: never take RUN_QUEUE
    // under a server lock). The last writer leaving is the READ end's edge
    // (EOF), the last reader leaving the WRITE end's (EPIPE/POLLERR).
    if let Some(e) = gone { give_back(i, e); }
    if w_edge { wake(pipe_end_key(i, false)); }
    if r_edge { wake(pipe_end_key(i, true)); }
}

// ── read(2) and write(2) ──────────────────────────────────────────────────────

/// Bring in the pages of `[ptr, ptr + len)` of the caller, for writing if `write` (the bytes stay as they are). Returns how
/// many bytes from `ptr` on can be used. May sleep: no lock may be held. Linux `fault_in_readable`, `fault_in_writeable`.
fn fault_in(ptr: usize, len: usize, write: bool) -> usize {
    use sched::uaccess::{cmpxchg_user_u32, load_user_u32};
    const PAGE: usize = mm::buddy::PAGE_SIZE;
    let Some(end) = ptr.checked_add(len) else { return 0 };
    let mut p = ptr;
    while p < end {
        let word = p & !3; // on the same page
        let mut seen = load_user_u32(word);
        while let (true, Some(v)) = (write, seen) {
            // Writes back what is there; another thread's store in between is seen and kept.
            match cmpxchg_user_u32(word, v, v) { Some(x) if x == v => break, x => seen = x }
        }
        if seen.is_none() { return p - ptr; }
        p = (p & !(PAGE - 1)) + PAGE;
    }
    len
}

/// read(2) on ring `i`: up to PIPE_READ_MAX bytes to `dst` (user or kernel memory). `Ok(0)` is end of input, EAGAIN empty
/// with a writer. EFAULT leaves the bytes in the pipe.
#[inline]
pub(super) fn read(i: RingId, dst: *mut u8, count: usize) -> Result<usize, i32> {
    match read_try(i, dst, count.min(PIPE_READ_MAX)) { Err(Short(n)) => read_slow(i, dst, n), Ok(r) => r }
}
/// write(2) on ring `i`: all of `count` or EAGAIN up to PIPE_BUF bytes, what fits for more. EPIPE without a reader.
#[inline]
pub(super) fn write(i: RingId, src: *const u8, count: usize) -> Result<usize, i32> {
    match write_try(i, src, count) { Err(Short(n)) => write_slow(i, src, count, n), Ok(r) => r }
}

/// A copy of this many bytes met a page that is not there; nothing has happened.
struct Short(usize);

/// One attempt. If the pipe is gone, every end is closed: end of input for a reader, no reader for a writer.
#[inline]
fn read_try(i: RingId, dst: *mut u8, max: usize) -> Result<Result<usize, i32>, Short> {
    let Some(mut r) = lock(i) else { return Ok(Ok(0)) };
    if r.busy() { return Ok(Err(-11)); }
    // No data yet: EAGAIN while a write end is open (the caller waits and tries again), else the end of input.
    if r.count == 0 { return Ok(if !r.no_writer() { Err(-11) } else { Ok(0) }); }
    let n = max.min(r.count);
    if n == 0 { return Ok(Ok(0)); }
    // The write end withholds POLLOUT while fewer than PIPE_BUF bytes
    // are free (see handle_poll's write-end arm and the atomic-write
    // rule in `write_try`), so only a drain that crosses that line
    // is a level change.
    let was_full = r.free() < PIPE_BUF;
    if !r.peek(dst, n) { return Err(Short(n)); }
    r.consume(n);
    let now_writable = r.free() >= PIPE_BUF;
    drop(r); // before waking pollers (K2 lock order)
    pipe_drained(i, was_full, now_writable, n);
    Ok(Ok(n))
}

#[inline]
fn write_try(i: RingId, src: *const u8, count: usize) -> Result<Result<usize, i32>, Short> {
    let Some(mut r) = lock(i) else { return Ok(Err(-32)) };
    if r.readers == 0 { return Ok(Err(-32)); } // EPIPE
    if count == 0 { return Ok(Ok(0)); }
    // PIPE_BUF atomicity: a write of at most PIPE_BUF bytes goes in
    // whole or not at all (EAGAIN; the kernel's blocking retry parks
    // the writer until the reader has freed enough). Larger writes
    // fill whatever is free and return the partial count; the kernel's sys_write
    // loops on blocking fds until all bytes are in (POSIX).
    let free = r.free();
    let n = if count > PIPE_BUF || free >= count { count.min(free) } else { 0 };
    // A full ring must report EAGAIN, never a zero-length write: Rust's
    // `write_all` maps Ok(0) to ErrorKind::WriteZero and gives up, so a
    // pipeline moving more than PIPE_RING_SIZE bytes failed outright
    // instead of applying backpressure. The kernel's sys_write blocks
    // and retries on EAGAIN for blocking fds (mirroring sys_read).
    if n == 0 { return Ok(Err(-11)); }
    let was_empty = r.count == 0;
    if !r.fill(src, n) { return Err(Short(n)); }
    r.append(n);
    drop(r); // before waking pollers (K2 lock order)
    pipe_filled(i, was_empty, n);
    Ok(Ok(n))
}

/// The bytes on their way when the pages of the caller's buffer do not stay. At most PIPE_BUF, so a small write stays whole.
type Bounce = [u8; PIPE_BUF];

/// A page of the buffer was missing: bring it in and try again; the second time by a buffer of the kernel's. What the
/// caller can use of its buffer is read; EFAULT if that is nothing.
#[cold]
#[inline(never)]
fn read_slow(i: RingId, dst: *mut u8, n: usize) -> Result<usize, i32> {
    let n = fault_in(dst as usize, n, true);
    if n == 0 { return Err(-14); }
    match read_try(i, dst, n) {
        Ok(r) => r,
        Err(Short(n)) => read_bounce(i, dst, n),
    }
}
#[cold]
#[inline(never)]
fn read_bounce(i: RingId, dst: *mut u8, n: usize) -> Result<usize, i32> {
    let mut b: Bounce = [0; PIPE_BUF];
    let n = match read_try(i, b.as_mut_ptr(), n.min(PIPE_BUF)) { Ok(r) => r?, Err(_) => return Err(-14) };
    if n == 0 { return Ok(0); }
    // The buffer could be written a moment ago. If another thread takes it away now, these bytes are lost.
    // SAFETY: `b` holds `n` bytes. The system call checked that `dst` is user memory; the copy survives a fault in it.
    let left = unsafe { sched::uaccess::copy_raw(dst, b.as_ptr(), n) };
    if left == n { Err(-14) } else { Ok(n - left) }
}

/// As [`read_slow`]. A buffer that ends early is written as far as it goes.
#[cold]
#[inline(never)]
fn write_slow(i: RingId, src: *const u8, count: usize, n: usize) -> Result<usize, i32> {
    let good = fault_in(src as usize, n, false);
    if good == 0 { return Err(-14); }
    let count = if good < n { good } else { count };
    match write_try(i, src, count) {
        Ok(r) => r,
        Err(_) => write_bounce(i, src, count),
    }
}
#[cold]
#[inline(never)]
fn write_bounce(i: RingId, src: *const u8, count: usize) -> Result<usize, i32> {
    let mut b: Bounce = [0; PIPE_BUF];
    let want = count.min(PIPE_BUF);
    // SAFETY: `b` has room for `want` bytes. The system call checked that `src` is user memory; the copy survives a fault in it.
    let n = want - unsafe { sched::uaccess::copy_raw(b.as_mut_ptr(), src, want) };
    if n == 0 { return Err(-14); }
    write_try(i, b.as_ptr(), n).unwrap_or(Err(-14))
}

// ── splice(2) ring access ─────────────────────────────────────────────────────
//
// splice moves bytes between a pipe and another descriptor without a user
// buffer. The kernel drives it (kernel/src/syscall.rs `sys_splice`) through
// these, which are the read and write arms of `handle_read`/`handle_write`
// cut at the point where the other end's I/O has to happen: the pipe side
// can be peeked and consumed separately, so bytes a file or socket did not
// accept stay in the pipe instead of being lost, and the writer side is
// sized to the space the ring has, so nothing ever waits on a full ring
// with the bytes held hostage in a kernel buffer. Every function takes
// the ring's lock itself, never with another VFS lock held, and wakes pollers
// exactly as the read/write arms do (after the lock is released).

/// The pipe end `fd` names: `(pipe, is_write)`. Good for the whole call, whatever becomes of `fd`.
pub fn pipe_end_of(pid: u32, fd: usize) -> Option<(RingId, bool)> {
    match vfs_get_node_kind(pid, fd)? {
        VnodeKind::Pipe { ring, is_write, .. } => Some((ring, is_write)),
        _ => None,
    }
}

/// Is `fd` a FIFO opened O_RDWR? [`pipe_end_of`] calls it a read end, but it is open for writing too.
pub fn pipe_rdwr(pid: u32, fd: usize) -> bool {
    matches!(vfs_get_node_kind(pid, fd), Some(VnodeKind::Pipe { rdwr: true, .. }))
}

/// What a splice parked on this pipe end waits for: data or end of input on
/// the read end, space or a vanished reader on the write end.
/// `false` also means that a read(2) or write(2) would answer EAGAIN now.
pub fn pipe_ready(ring: RingId, is_write: bool) -> bool {
    let Some(mut r) = lock(ring) else { return true };
    if is_write { r.readers == 0 || r.free() > 0 } else { !r.busy() && (r.count > 0 || r.no_writer()) }
}

/// The wake a drain of `n` bytes owes the write end: at once only when the end turned writable, which is all a parked
/// writer can wait for; for the rest (edge-triggered epoll) with the next tick, as in [`pipe_filled`]. Only the write end:
/// a drain never makes the read end ready, and the reader, parked again by then, would be woken for nothing.
fn pipe_drained(ring: RingId, was_full: bool, now_writable: bool, n: usize) {
    if n == 0 { return; }
    if was_full && now_writable { sched::wake_poll_key(pipe_wkey(ring)); }
    else                        { sched::request_poll_wake_key(pipe_wkey(ring)); }
}

/// The wake an append of `n` bytes owes the read end.
///
/// A reader parked in poll/epoll_wait on the read end has a new
/// POLLIN edge (K2 real blocking — the seq bump above alone no
/// longer suffices once the reader actually sleeps).
///
/// THE HERD. `sched::wake_poll` is not a targeted wake: there is one
/// global POLL_WAIT_CHANNEL, so it wakes EVERY parked poller in the
/// system, each of which then re-probes its entire interest set
/// through the fd table and ring locks. Calling it
/// unconditionally charges that to every write(2), however small.
/// Rust's `std::io::Stderr` is unbuffered, so tracing's fmt layer
/// emits one write per format fragment: cosmic-comp's ~4.4 KB of
/// startup logging is thousands of writes down a launch-pad pipe,
/// thousands of herds, and a cosmic-session handshake that took
/// ~40 s on 4 vCPUs against ~2.4 s with the same output redirected
/// to a file (the file path calls wake_poll never).
///
/// WHY THE EDGE IS ENOUGH. A poller only ever parks after its
/// re-probe said "not ready": epoll_wait's three-phase block
/// (kernel/src/syscall.rs ~:7156) publishes Blocked, RE-probes, and
/// cancels if anything is ready, so a reader cannot be asleep on a
/// ring it has been told holds data. A blocking read()er likewise
/// only returns to its retry loop on EAGAIN, which `read_try`
/// answers only when `count == 0`. So a parked POLLIN waiter implies
/// an empty ring, and `was_empty` is exactly the transition that can
/// release one.
///
/// WHY THE OTHER CASE IS DEFERRED, NOT DROPPED. One poller CAN park
/// with data queued: an EPOLLET interest that was already delivered
/// for the current `seq` does not re-fire until `seq` moves again
/// (`fire = cur != 0 && seq != last_seq`), so it can re-enter
/// epoll_wait while the ring is non-empty. A write that leaves the
/// ring non-empty still moves `seq` and so still owes that interest
/// a wake. `request_poll_wake` hands it to the 100 Hz tick, which
/// collapses any number of such writes into one herd and bounds the
/// extra latency at ~10 ms. Dropping it instead would be a real lost
/// wake: POLL_SAFETY_WAKE is off and an epoll_wait(-1) waiter has no
/// deadline, so nothing else would ever wake it.
fn pipe_filled(ring: RingId, was_empty: bool, n: usize) {
    if n == 0 { return; }
    if was_empty { sched::wake_poll_key(pipe_rkey(ring)); }
    else         { sched::request_poll_wake_key(pipe_rkey(ring)); }
}

/// Copy up to `max` bytes from the front of `ring` into kernel memory at
/// `dst` for a splice that writes them somewhere. `Ok(0)` is end of input
/// (empty, no writer left), `Err(-11)` empty with a writer still open. After
/// `Ok(n)`, n > 0, other readers wait until [`pipe_taken`] says how many of the
/// bytes went, or the thread is killed ([`Kept`]): on Linux the pipe is locked
/// as long.
pub fn pipe_take(ring: RingId, dst: *mut u8, max: usize) -> Result<usize, i32> {
    let Some(mut r) = lock(ring) else { return Ok(0) };
    if r.busy() { return Err(-11); }
    if r.count == 0 { return if !r.no_writer() { Err(-11) } else { Ok(0) }; }
    let n = max.min(r.count);
    if !r.peek(dst, n) { return Err(-14); }
    if n > 0 { r.taking = TAKING; keep(Kept::Take(ring)); }
    Ok(n)
}

/// Ends a [`pipe_take`]: `n` of its bytes were delivered, the rest stays.
pub fn pipe_taken(ring: RingId, n: usize) {
    let (was_full, now_writable, n, wake) = {
        let Some(mut r) = lock(ring) else { kept_done(); return };
        let wake = r.taking == AWAITED;
        r.taking = 0;
        kept_done();
        let n = n.min(r.count);
        let was_full = r.free() < PIPE_BUF;
        r.consume(n);
        (was_full, r.free() >= PIPE_BUF, n, wake && (r.count > 0 || r.no_writer()))
    };
    if wake { sched::wake_poll_key(pipe_rkey(ring)); }
    pipe_drained(ring, was_full, now_writable, n);
}

/// The bytes vmsplice(2) can add to `ring` now. EPIPE without a reader.
pub fn pipe_space(ring: RingId) -> Result<usize, i32> {
    match lock(ring) { Some(r) if r.readers != 0 => Ok(r.free()), _ => Err(-32) }
}
/// [`read`] and [`write`] on a pipe the call has found already.
pub fn pipe_read(ring: RingId, dst: usize, count: usize) -> Result<usize, i32> { read(ring, dst as *mut u8, count) }
pub fn pipe_write(ring: RingId, src: usize, count: usize) -> Result<usize, i32> { write(ring, src as *const u8, count) }

/// Reserve up to `max` bytes of free space in `ring` for a splice that is
/// about to read its source; returns how many were reserved (0 when full)
/// or `Err(-32)` (EPIPE) once no reader is left. Every reservation is ended
/// by exactly one [`pipe_commit`]. Until then no other writer can take that
/// space, so a writer racing into the same pipe can no longer leave the
/// splice holding bytes it consumed from a socket or console and has
/// nowhere to put. A thread that is killed before that ends it too ([`Kept`]).
pub fn pipe_reserve(ring: RingId, max: usize) -> Result<usize, i32> {
    let Some(mut r) = lock(ring) else { return Err(-32) };
    if r.readers == 0 { return Err(-32); }
    let n = max.min(r.free());
    r.reserved += n;
    if n > 0 { keep(Kept::Space(ring, n)); }
    Ok(n)
}

/// What a call has registered with a pipe while it waits. The thread's scheduler slot has it, one at a time: a thread that is
/// killed there does not run the rest of its call. Set and cleared under the lock of what it is about, so that there is no
/// moment without an owner, or with two.
pub(super) enum Kept {
    /// Bytes reserved by [`pipe_reserve`].
    Space(RingId, usize),
    /// The front of the pipe ([`pipe_take`]).
    Take(RingId),
    /// The end a blocking FIFO open holds before it has a descriptor (true: the write end).
    End(RingId, bool),
}
pub(super) fn keep(k: Kept) {
    let (id, v) = match k { Kept::Space(id, n) => (id, (n as u64) << 2), Kept::End(id, w) => (id, 1 | (w as u64) << 1), Kept::Take(id) => (id, 2) };
    // Nothing was there. (If something was, it could not be given back here: its lock may be the one held.)
    if let Some(old) = sched::task_kept_swap(Some(sched::TaskKept::new(kept_drop, id.to_bits(), v))) { old.forget(); }
}
/// The call has given it back, or handed it on.
pub(super) fn kept_done() { if let Some(k) = sched::task_kept_swap(None) { k.forget(); } }
/// The thread is gone. Runs where a dead task is freed: no wake-up at once.
fn kept_drop(id: u64, v: u64) {
    let id = RingId::from_bits(id);
    if v & 1 != 0 { return drop_end(id, v & 2 != 0, false, sched::request_poll_wake_key); }
    if v == 2 {
        if let Some(mut r) = lock(id) { r.taking = 0; }
        sched::request_poll_wake_key(pipe_rkey(id));
        return;
    }
    let mut trash = Default::default();
    let gone = {
        let Some(mut r) = lock(id) else { return };
        r.reserved = r.reserved.saturating_sub((v >> 2) as usize);
        r.seq = r.seq.wrapping_add(1);
        r.settle(&mut trash)
    };
    if let Some(e) = gone { give_back(id, e); }
    sched::request_poll_wake_key(pipe_wkey(id));
}

/// End a [`pipe_reserve`] of `reserved` bytes: append the `n <= reserved`
/// bytes of kernel memory at `src` the splice read, and give the rest of the
/// reservation back. Returns `n`, or `Err(-32)` (EPIPE) when the last reader
/// left meanwhile (the bytes are dropped, as Linux drops a pipe's contents
/// with its last reader).
pub fn pipe_commit(ring: RingId, src: *const u8, n: usize, reserved: usize) -> Result<usize, i32> {
    let n = n.min(reserved);
    let mut trash = Default::default();
    let (was_empty, was_full, now_writable, released, res, gone) = {
        let Some(mut r) = lock(ring) else { kept_done(); return Err(-32) };
        let was_full = r.free() < PIPE_BUF;
        r.reserved = r.reserved.saturating_sub(reserved);
        kept_done();
        let was_empty = r.count == 0;
        // The reservation kept this space free: it all fits.
        let res = if r.readers == 0 { Err(-32) } else if r.fill(src, n) { r.append(n); Ok(n) } else { Err(-14) };
        let done = *res.as_ref().unwrap_or(&0);
        if done < reserved { r.seq = r.seq.wrapping_add(1); }
        let writable = r.free() >= PIPE_BUF;
        (was_empty, was_full, writable, reserved - done, res, r.settle(&mut trash))
    };
    if let Some(e) = gone { give_back(ring, e); }
    if let Ok(done) = res { pipe_filled(ring, was_empty, done); }
    // Space handed back is space a parked writer may be waiting for.
    pipe_drained(ring, was_full, now_writable, released);
    res
}

/// Move up to `max` bytes from ring `src` to ring `dst` with both locked.
/// `Ok(0)` = `src` is at end of
/// input; `Err(-11)` = nothing can move now (src empty with a writer, or dst
/// full); `Err(-32)` = `dst` has no reader. With `peek` (tee(2)) the bytes
/// are copied but stay in `src`.
pub fn pipe_to_pipe(src: RingId, dst: RingId, max: usize, peek: bool) -> Result<usize, i32> {
    if src == dst { return Err(-22); }
    // Two pipes that had the same ring, one after the other: at least one of them is gone.
    if src.idx == dst.idx { return if lock(dst).is_some() { Ok(0) } else { Err(-32) }; }
    let (n, src_full, src_writable, dst_empty) = {
        // The lower number first, so that two splices in opposite directions cannot wait for each other.
        let (s, d);
        if src.idx < dst.idx { s = lock(src); d = lock_second(dst); } else { d = lock(dst); s = lock_second(src); }
        let Some(mut d) = d else { return Err(-32) };
        let Some(mut s) = s else { return Ok(0) };
        if d.readers == 0 { return Err(-32); }
        if s.busy() { return Err(-11); }
        if s.count == 0 { return if !s.no_writer() { Err(-11) } else { Ok(0) }; }
        let n = max.min(s.count).min(d.free());
        if n == 0 { return Err(-11); }
        let dst_empty = d.count == 0;
        let src_full = s.free() < PIPE_BUF;
        let first = n.min(PIPE_RING_SIZE - s.read_pos);
        if !d.fill(s.buf.mem[s.read_pos..].as_ptr().cast(), first) { return Err(-11); }
        d.append(first);
        if n > first {
            if !d.fill(s.buf.mem.as_ptr().cast(), n - first) { return Err(-11); }
            d.append(n - first);
        }
        if !peek { s.consume(n); }
        (n, src_full, s.free() >= PIPE_BUF, dst_empty)
    };
    if !peek { pipe_drained(src, src_full, src_writable, n); }
    pipe_filled(dst, dst_empty, n);
    Ok(n)
}
