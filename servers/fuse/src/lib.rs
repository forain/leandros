//! FUSE (filesystem in userspace): `/dev/fuse` plus the mount side.
//!
//! A userland daemon opens `/dev/fuse`, passes the fd to
//! `mount(src, dir, "fuse[.sub]", flags, "fd=N,rootmode=...,user_id=...")`
//! and then serves the kernel protocol 7.x by read()/write() on that fd.
//! Every filesystem call that reaches the mount's IPC port is turned into a
//! request, queued on the connection and the caller parks until the daemon
//! writes the matching reply. The daemon dying (last close of the device
//! fd) aborts the connection: queued and later requests fail with ENOTCONN.
//!
//! The VFS speaks paths, FUSE speaks node ids, so each path operation walks
//! the path with LOOKUP and FORGETs what it looked up when done; an open
//! file keeps the one lookup of its node until RELEASE.
#![no_std]
extern crate alloc;

mod proto;
pub mod kenv;
#[cfg(feature = "kernel")]
mod ops;
pub mod transport;
pub mod fs;

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
#[cfg(feature = "kernel")]
use core::sync::atomic::{AtomicU32, Ordering};
#[cfg(feature = "kernel")]
use ipc::{port, Message};
use proto::*;
use spin::Mutex;
use transport::{Fail, Wait};

pub(crate) const ENOTCONN: i32 = -107;

/// Credentials a request is sent with.
pub struct Cr { pub uid: u32, pub gid: u32, pub pid: u32 }

#[cfg_attr(not(feature = "kernel"), allow(dead_code))] // ops.rs
pub(crate) struct OFile {
    pub nodeid: u64,
    pub fh: u64,
    pub dir: bool,
    pub pos: u64,
    pub path: Vec<u8>,
}

/// A request without its answer. `held`: nodes (0: none) that stay held for a `Left` one until the answer is there.
/// `uid`: whose limit of `Left` requests it counts for, if anybody's.
pub(crate) struct Req { pub unique: u64, pub op: u32, pub who: Who, pub held: [u64; 2], pub uid: Option<u32> }
/// Who takes the answer: the caller that waits, nobody (it did not want one), or nobody any more.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Who { Caller, Nobody, Left }

#[cfg_attr(not(feature = "kernel"), allow(dead_code))] // some fields are only read by the built-in server (ops.rs)
pub(crate) struct Conn {
    pub open_id: u32,
    pub mounted: bool,
    /// Registered with the VFS: an umount finds the mount from here on.
    pub live: bool,
    /// The block device a `fuseblk` mount claims.
    #[cfg(feature = "kernel")]
    pub dev: Option<usize>,
    pub port: u32,
    pub prefix: &'static str,
    pub dead: bool,
    pub uid: u32,
    pub gid: u32,
    pub allow_other: bool,
    pub rdonly: bool,
    /// Even: an INTERRUPT has the id of its request, plus one.
    pub next_unique: u64,
    /// The daemon answered an INTERRUPT with ENOSYS: it gets no more.
    pub no_interrupt: bool,
    pub pending: VecDeque<Vec<u8>>,
    pub inflight: Vec<Req>,
    /// How many of `inflight` are `Who::Left`.
    pub nleft: usize,
    pub replies: Vec<(u64, i32, Vec<u8>)>,
    pub init_done: bool,
    pub max_write: u32,
    pub files: Vec<Option<OFile>>,
    pub seq: u64,
    /// Replies taken from the daemon so far (a stalled-writeback latch clears when this moves).
    pub nreplies: u64,
    /// `nreplies` when the write-back of an ending process gave up waiting (`u64::MAX`: never): until the daemon answers
    /// something again, others that end do not wait at all.
    pub stalled: u64,
    pub init: transport::InitInfo,
    pub default_perms: bool,
    /// Requests go through `fscore::serve` over a `FuseFs` (else the legacy path walker in ops.rs).
    #[cfg(feature = "kernel")]
    pub serve: Option<Arc<fscore::serve::Serve>>,
    pub fsx: Option<Arc<fs::FuseFs>>,
}

pub(crate) static CONNS: Mutex<Vec<Option<Conn>>> = Mutex::new(Vec::new());
#[cfg(feature = "kernel")]
static DEV_PORT: AtomicU32 = AtomicU32::new(0);
/// Knob `fscore.fs=` (kernel command line): FUSE mounts go through `fscore::serve` unless `fscore.fs=` says
/// `none` or `-fuse`; mount option `fscore=0|1` overrides per mount.
#[cfg(feature = "kernel")]
static FSCORE_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Read the `fscore.fs=` knob from the kernel command line.
#[cfg(feature = "kernel")]
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("fscore.fs=") {
            FSCORE_ON.store(!v.split(',').any(|x| x == "none" || x == "-fuse"), Ordering::Relaxed);
        }
    }
}

pub(crate) fn conn_mut(g: &mut Vec<Option<Conn>>, ci: usize) -> Option<&mut Conn> {
    g.get_mut(ci).and_then(|c| c.as_mut())
}
fn conn_by_open(g: &Vec<Option<Conn>>, open_id: u32) -> Option<usize> {
    g.iter().position(|c| c.as_ref().map_or(false, |c| c.open_id == open_id))
}
#[cfg(feature = "kernel")]
pub(crate) fn conn_by_port(p: u32) -> Option<usize> {
    CONNS.lock().iter().position(|c| c.as_ref().map_or(false, |c| c.mounted && c.port == p))
}

#[cfg(feature = "kernel")]
fn arg(m: &Message, n: usize) -> u64 {
    u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap())
}
#[cfg(feature = "kernel")]
pub(crate) fn reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}

/// `fscore::fast` backend: positional pread/pwrite go straight to the daemon with the caller's
/// credentials; mmap/exec stay on the message path (a fault cannot wait for the daemon).
#[cfg(feature = "kernel")]
fn remote_cx(pid: u32) -> fscore::Cx { let c = kenv::cred_of(pid); fscore::Cx { pid, fsuid: c.euid, fsgid: c.egid, ..fscore::Cx::default() } }
#[cfg(feature = "kernel")]
struct FuseFast;
#[cfg(feature = "kernel")]
static FUSE_FAST: FuseFast = FuseFast;

#[cfg(feature = "kernel")]
impl fscore::fast::FastFs for FuseFast {
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, pid: u32) -> Option<isize> {
        Some(ops::fast_pread(port, file_id, dst as u64, len, pos, pid))
    }
    fn pwrite(&self, port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> Option<isize> {
        Some(ops::fast_pwrite(port, file_id, src as u64, len, pos, append, pid))
    }
    // Shared / private file mappings go through the page cache (`fs/cache.rs`); only the fscore::serve path has the
    // open-file table they need (a legacy `fscore=0` mount answers `ino_of` with None and keeps the eager copy).
    fn can_map(&self) -> bool { true }
    /// The faults of an executable image read through the handle exec opened, like those of a mapping.
    fn can_exec(&self) -> bool { true }
    fn remote(&self) -> bool { true }
    fn ino_of(&self, port: u32, file_id: u64) -> Option<u64> {
        match fscore::serve::get(port)?.file(file_id) { Some((ino, false)) => Some(ino), _ => None }
    }
    fn hold_open(&self, port: u32, file_id: u64, flags: u32, pid: u32) -> Option<u64> {
        fscore::serve::get(port)?.dup_file(file_id, flags, &remote_cx(pid))
    }
    fn open_flags(&self, port: u32, file_id: u64) -> u32 { fscore::serve::get(port).map_or(0, |sv| sv.file_oflags(file_id)) }
    fn fsync_file(&self, port: u32, file_id: u64, datasync: bool) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, fh, ..)) => match sv.fs.fsync(fscore::Ino(ino), fh, datasync) { Ok(()) => 0, Err(e) => e.neg() as isize },
            _ => -9,
        }
    }
    fn flush_file(&self, port: u32, file_id: u64) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, ..)) => { sv.fs.flush_pages(fscore::Ino(ino)); 0 }
            _ => -9,
        }
    }
    // A store through a mapping waits like a write(2) while the mount has its share of dirty pages.
    fn page_mkwrite_sleeps(&self, port: u32, _ino: u64) -> bool { fscore::kstore::remote_store_waits(port) }
    fn page_mkwrite_sleep(&self, port: u32, _ino: u64, _pgoff: u64) -> isize { fscore::kstore::remote_store_wait(port) }
    /// A fault reads through the open handle the mapping holds (`hold_open`), with the faulting process's credentials.
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        let Some(sv) = fscore::serve::get(port) else { return -9 };
        match sv.file_info(file_id) {
            Some((ino, false, fh, ..)) => match sv.fs.read_fault(fscore::Ino(ino), fh, pos, dst, len, &remote_cx(kenv::current_pid())) {
                Ok(n) => n as isize, Err(e) => e.neg() as isize },
            _ => -9,
        }
    }
    fn close(&self, port: u32, file_id: u64) { ops::fast_close(port, file_id) }
}

/// Register `/dev/fuse` (char 10:229). Returns the device server's port.
#[cfg(feature = "kernel")]
pub fn init(owner_pid: u32) -> Option<u32> {
    let p = port::create(owner_pid)?;
    port::register_kernel_handler(p, dev_handle);
    DEV_PORT.store(p, Ordering::Relaxed);
    vfs_server::register_device_notify_open("/dev/fuse", p, 0, 10, 229);
    Some(p)
}

/// Does `(port, dev_id)` name `/dev/fuse`?
#[cfg(feature = "kernel")]
pub fn is_fuse_device(p: u32, dev_id: u32) -> bool {
    p != 0 && p == DEV_PORT.load(Ordering::Relaxed) && dev_id == 0
}

fn build(op: u32, unique: u64, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Vec<u8> { build_in(Vec::new(), op, unique, nodeid, c, parts) }
/// [`build`] in the memory of `v`, which is empty.
fn build_in(mut v: Vec<u8>, op: u32, unique: u64, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Vec<u8> {
    let body: usize = parts.iter().map(|p| p.len()).sum();
    v.reserve_exact(IN_HDR + body);
    v.extend_from_slice(&((IN_HDR + body) as u32).to_le_bytes());
    v.extend_from_slice(&op.to_le_bytes());
    v.extend_from_slice(&unique.to_le_bytes());
    v.extend_from_slice(&nodeid.to_le_bytes());
    v.extend_from_slice(&c.uid.to_le_bytes());
    v.extend_from_slice(&c.gid.to_le_bytes());
    v.extend_from_slice(&c.pid.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    for p in parts { v.extend_from_slice(p); }
    v
}

/// A request for `push`, which gives it its id. Made before any lock: it can be 1 MiB. ENOMEM without memory for a big one.
pub(crate) fn message(op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<Vec<u8>, i32> {
    let n = IN_HDR + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut v = Vec::new();
    if n > 8192 && v.try_reserve_exact(n).is_err() { return Err(-12); }
    Ok(build_in(v, op, 0, nodeid, c, parts))
}

/// Queue a request that gets no reply (FORGET).
#[cfg(feature = "kernel")]
pub(crate) fn post(ci: usize, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) { post_g(ci, None, op, nodeid, c, parts) }

/// `conn_mut` that also insists on the connection generation (`open_id`) a transport was built
/// for: a slot reused by a newer connection is not the one the caller talks to.
pub(crate) fn conn_g(g: &mut Vec<Option<Conn>>, ci: usize, gen: Option<u32>) -> Option<&mut Conn> {
    conn_mut(g, ci).filter(|c| gen.map_or(true, |x| c.open_id == x))
}

pub(crate) fn post_g(ci: usize, gen: Option<u32>, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) {
    {
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, ci, gen) else { return };
        if cn.dead { return; }
        let u = cn.next_unique; cn.next_unique += 2;
        cn.pending.push_back(build(op, u, nodeid, c, parts));
        cn.seq += 1;
    }
    kenv::wake_class(POLL_CLASS, 1);
}

/// Queue a request that wants a reply; returns its unique id.
/// Poll class of FUSE (`sched::poll_class::FUSE`): index 0 pollers of FUSE files, index 1 FUSE's own POLL traffic.
pub const POLL_CLASS: u32 = 31;

#[cfg(feature = "kernel")]
pub(crate) fn push(ci: usize, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]], how: &Wait) -> Result<u64, i32> { push_g(ci, None, message(op, nodeid, c, parts)?, [0; 2], how) }

pub(crate) fn push_g(ci: usize, gen: Option<u32>, mut msg: Vec<u8>, held: [u64; 2], how: &Wait) -> Result<u64, i32> {
    let (op, user) = (u32_at(&msg, 4), u32_at(&msg, 24));
    // What must reach the daemon never waits here: written pages and the last requests of a handle.
    let must = how.nosig || how.keep || how.nowait;
    let unique = loop {
        {
            let mut g = CONNS.lock();
            let cn = conn_g(&mut g, ci, gen).ok_or(ENOTCONN)?;
            if cn.dead { return Err(ENOTCONN); }
            if must || cn.left_of(user) < MAX_LEFT {
                let u = cn.next_unique; cn.next_unique += 2;
                // Written pages may go out for somebody else than the writer.
                let uid = if how.nosig || how.nowait { None } else { Some(user) };
                let who = if how.nowait { cn.nleft += 1; Who::Left } else { Who::Caller };
                cn.inflight.push(Req { unique: u, op, who, held, uid });
                msg[8..16].copy_from_slice(&u.to_le_bytes());
                cn.pending.push_back(msg);
                cn.seq += 1;
                break u;
            }
        }
        if kenv::fatal() { return Err(-4); }
        kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
        kenv::poll_commit();
    };
    // FUSE's own traffic wakes the daemon and the waiters (broadcast-mask sleepers), not the pollers of FUSE files: each of
    // those wakes would make a poller send FUSE_POLL again (a spin). Those are woken by NOTIFY_POLL and by connection death.
    kenv::wake_class(POLL_CLASS, 1);
    Ok(unique)
}

/// Requests the daemon has taken whose caller was killed, for one user of a connection. With this many new requests of that
/// user wait, until it is killed, for the daemon to answer some: it cannot make the kernel keep more and more of them, and
/// nobody else notices.
const MAX_LEFT: usize = 2048;

impl Conn {
    /// The connection is over. Nothing is answered any more; callers that still wait see `dead`. The rest is for `give_back`.
    fn end(&mut self) -> Vec<Req> {
        self.dead = true;
        self.pending.clear();
        self.nleft = 0;
        core::mem::take(&mut self.inflight)
    }

    /// How many requests user `uid` left behind; 0 while all users together are below the limit.
    fn left_of(&self, uid: u32) -> usize {
        if self.nleft < MAX_LEFT { return 0; }
        self.inflight.iter().filter(|e| e.who == Who::Left && e.uid == Some(uid)).count()
    }

    /// Tell the daemon that the caller of `unique` got a signal.
    fn interrupt(&mut self, unique: u64) {
        if self.no_interrupt { return; }
        self.pending.push_back(build(INTERRUPT, unique | 1, 0, &Cr { uid: 0, gid: 0, pid: 0 }, &[&unique.to_le_bytes()]));
        self.seq += 1;
    }
}
/// How long the write-back of a process that ends still waits for one answer, as long as the daemon answers anything at all.
const EXIT_GRACE_NS: u64 = 1_000_000_000;

/// Wait for the answer to `unique` as `how` says. A signal does not end the wait, as on Linux: the daemon gets an
/// INTERRUPT once it has read the request, and its answer counts. Only the end of the process ends the wait: a request that
/// was not read yet is taken back then, one that was stays noted as `Left` until its answer comes.
/// The caller has a `kenv::MustFinish` from before the push on.
pub(crate) fn wait_g(ci: usize, gen: Option<u32>, unique: u64, how: &Wait) -> Result<Vec<u8>, Fail> {
    // The daemon was told about a signal (once is enough).
    let mut told = false;
    let start = kenv::monotonic_ns();
    loop {
        if let Some(r) = take_reply(ci, gen, unique) { return r.map_err(Fail::from); }
        // Written pages: no signal, only the end of the process, and that after a moment. The answer is awaited by others.
        let end = kenv::fatal() && (!how.nosig || {
            let mut g = CONNS.lock();
            conn_g(&mut g, ci, gen).map_or(true, |cn| {
                if kenv::monotonic_ns() - start >= EXIT_GRACE_NS { cn.stalled = cn.nreplies; }
                cn.stalled == cn.nreplies
            })
        });
        if end || !how.nosig && !how.quiet && !told && kenv::has_signal() {
            // The request leaves the queue here and is freed after the lock.
            let mut _unread = None;
            let mut left = false;
            {
                let mut g = CONNS.lock();
                let Some(cn) = conn_g(&mut g, ci, gen) else { return Err(Fail::from(ENOTCONN)) };
                // Answered, or the connection died, since the look above.
                if cn.dead || cn.replies.iter().any(|r| r.0 == unique) { continue; }
                let Some(i) = cn.inflight.iter().position(|e| e.unique == unique) else { return Err(Fail::from(-4)) };
                let at = cn.pending.iter().position(|r| u64_at(r, 8) == unique);
                match at {
                    Some(k) if end && !how.keep => { _unread = cn.pending.remove(k); cn.inflight.remove(i); }
                    _ => {
                        // Not before the daemon has the request itself: until then this comes by again.
                        if at.is_none() && !how.nosig && !how.quiet && !told { cn.interrupt(unique); told = true; }
                        if end { cn.inflight[i].who = Who::Left; cn.nleft += 1; left = true; }
                    }
                }
            }
            if told { kenv::wake_class(POLL_CLASS, 1); }
            if left || _unread.is_some() { return Err(Fail { err: -4, left }); }
        }
        kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
        if let Some(r) = take_reply(ci, gen, unique) { kenv::poll_cancel(); return r.map_err(Fail::from); }
        kenv::poll_commit();
    }
}

/// A `NOTIFY_REPLY` request answering the server's RETRIEVE `notify_unique` (no reply expected).
pub(crate) fn notify_reply_g(ci: usize, gen: Option<u32>, unique: u64, nodeid: u64, parts: &[&[u8]]) {
    {
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, ci, gen) else { return };
        if cn.dead { return; }
        cn.pending.push_back(build(proto::NOTIFY_REPLY, unique, nodeid, &Cr { uid: 0, gid: 0, pid: 0 }, parts));
        cn.seq += 1;
    }
    kenv::wake_class(POLL_CLASS, 1);
}

/// Send a request and park until the daemon answers. `Ok(body)` or `Err(-errno)`.
#[cfg(feature = "kernel")]
pub(crate) fn call(ci: usize, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<Vec<u8>, i32> {
    // The last requests of a handle reach the daemon also when the caller is being killed.
    let how = Wait { keep: matches!(op, FLUSH | RELEASE | RELEASEDIR), ..Wait::default() };
    let _stay = kenv::MustFinish::new();
    let u = push(ci, op, nodeid, c, parts, &how)?;
    wait_g(ci, None, u, &how).map_err(|f| f.err)
}

fn take_reply(ci: usize, gen: Option<u32>, unique: u64) -> Option<Result<Vec<u8>, i32>> {
    let mut g = CONNS.lock();
    let Some(cn) = conn_g(&mut g, ci, gen) else { return Some(Err(ENOTCONN)) };
    if let Some(i) = cn.replies.iter().position(|r| r.0 == unique) {
        let (_, e, d) = cn.replies.remove(i);
        cn.inflight.retain(|x| x.unique != unique);
        return Some(if e < 0 { Err(e) } else { Ok(d) });
    }
    if cn.dead {
        cn.inflight.retain(|x| x.unique != unique);
        return Some(Err(ENOTCONN));
    }
    None
}

// ── /dev/fuse ────────────────────────────────────────────────────────────────
//
// One function per device operation; the kernel build calls them from the ipc device handler, the
// module build from its `KChrOps` table (modules/fuse).

/// A new open file description of `/dev/fuse`: a connection that is not mounted yet.
pub fn dev_open(open_id: u32) {
    let mut g = CONNS.lock();
    if conn_by_open(&g, open_id).is_some() { return; }
    let cn = Conn {
        open_id, mounted: false, live: false, port: 0, prefix: "", dead: false, uid: 0, gid: 0,
        allow_other: false, rdonly: false, next_unique: 2, no_interrupt: false, pending: VecDeque::new(),
        inflight: Vec::new(), nleft: 0, replies: Vec::new(), init_done: false,
        max_write: 4096, files: Vec::new(), seq: 0, nreplies: 0, stalled: u64::MAX,
        init: transport::InitInfo::default(), default_perms: false,
        #[cfg(feature = "kernel")] serve: None,
        fsx: None,
        #[cfg(feature = "kernel")] dev: None,
    };
    match g.iter().position(|c| c.is_none()) {
        Some(i) => g[i] = Some(cn),
        None => g.push(Some(cn)),
    }
}

/// read(2) on the device: the next queued request. Bytes read, or `-errno` (EAGAIN: none queued).
pub fn dev_read(open_id: u32, buf: *mut u8, count: usize) -> i64 {
    let req = {
        let mut g = CONNS.lock();
        let Some(ci) = conn_by_open(&g, open_id) else { return -19 };
        let cn = conn_mut(&mut g, ci).unwrap();
        match cn.pending.pop_front() {
            Some(r) if r.len() > count => { cn.pending.push_front(r); return -22; }
            Some(r) => r,
            None => return if cn.dead { -19 } else { -11 },
        }
    };
    let left = unsafe { kenv::copy_raw(buf, req.as_ptr(), req.len()) };
    if left != 0 {
        // The daemon will not see it again: its caller gets EIO, as on Linux. (The id of a NOTIFY_REPLY is the daemon's own.)
        if u32_at(&req, 4) != proto::NOTIFY_REPLY { let _ = deliver(open_id, u64_at(&req, 8), -5, Vec::new()); }
        return -14;
    }
    req.len() as i64
}

/// The largest answer to a request: the data of the largest READ. A notification (STORE) may be larger, up to `MAX_NOTE`.
const MAX_REPLY: usize = OUT_HDR + (1 << 20);
const MAX_NOTE: usize = 4 << 20;

/// write(2) on the device: exactly one reply or notification of the daemon, whole. Anything else is EINVAL, as on Linux:
/// nothing is kept for a later write. ENOENT: nobody asked, or the answer is there already. Without memory for the answer the
/// request ends with ENOMEM, for the caller too: the daemon will not send it again.
pub fn dev_write(open_id: u32, buf: *const u8, count: usize) -> i64 {
    if count < OUT_HDR || count > MAX_NOTE { return -22; }
    let mut h = [0u8; OUT_HDR];
    if unsafe { kenv::copy_raw(h.as_mut_ptr(), buf, OUT_HDR) } != 0 { return -14; }
    let (code, unique) = (u32_at(&h, 4) as i32, u64_at(&h, 8));
    if u32_at(&h, 0) as usize != count || unique != 0 && count > MAX_REPLY { return -22; }
    // A server error is -1..-511.
    if unique != 0 && (code > 0 || code <= -512) { return -22; }
    let n = count - OUT_HDR;
    if unique & 1 != 0 { return interrupt_reply(open_id, unique & !1, code, n).map_or_else(|e| e, |_| count as i64); }
    let mut body: Vec<u8> = Vec::new();
    let nomem = body.try_reserve_exact(n).is_err();
    if nomem && unique == 0 { return -12; }
    let (code, n) = if nomem { (-12, 0) } else { (code, n) };
    body.resize(n, 0);
    if n != 0 && unsafe { kenv::copy_raw(body.as_mut_ptr(), buf.wrapping_add(OUT_HDR), n) } != 0 { return -14; }
    if unique == 0 {
        let fsx = {
            let mut g = CONNS.lock();
            let Some(cn) = conn_by_open(&g, open_id).and_then(|ci| conn_mut(&mut g, ci)).filter(|c| !c.dead) else { return -19 };
            cn.fsx.clone()
        };
        if let Some(f) = fsx { f.notify(code, &body); }
        return count as i64;
    }
    match deliver(open_id, unique, code, body) {
        Err(e) => e,
        Ok(()) => if nomem { -12 } else { count as i64 },
    }
}

/// The answer to request `unique` goes to whoever it is for. ENODEV: the connection is over; ENOENT: no such request.
fn deliver(open_id: u32, unique: u64, code: i32, body: Vec<u8>) -> Result<(), i64> {
    let (got, fsx) = {
        let mut g = CONNS.lock();
        let cn = conn_by_open(&g, open_id).and_then(|ci| conn_mut(&mut g, ci)).filter(|c| !c.dead).ok_or(-19)?;
        (process_reply(cn, unique, code, body), cn.fsx.clone())
    };
    match got {
        Got::Wake => kenv::wake_class(POLL_CLASS, 1),
        Got::Left(r, res) => if let Some(f) = fsx { f.answered(r.op, r.held, unique, res.as_deref().map_err(|e| *e)) },
        Got::Dead(reqs) => { give_back(fsx, reqs); kenv::wake_poll(); }
        Got::Nothing => {}
        Got::Unknown => return Err(-2),
    }
    Ok(())
}

/// The daemon answers the INTERRUPT of `unique`: ENOSYS, it does not know them; EAGAIN, not yet, ask again. Anything else
/// changes nothing. ENOENT: the request itself was answered meanwhile.
fn interrupt_reply(open_id: u32, unique: u64, err: i32, body: usize) -> Result<(), i64> {
    {
        let mut g = CONNS.lock();
        let cn = conn_by_open(&g, open_id).and_then(|ci| conn_mut(&mut g, ci)).filter(|c| !c.dead).ok_or(-19)?;
        if !cn.inflight.iter().any(|e| e.unique == unique) { return Err(-2); }
        if body != 0 { return Err(-22); }
        match err {
            -38 => { cn.no_interrupt = true; return Ok(()); }
            -11 => cn.interrupt(unique),
            _ => return Ok(()),
        }
    }
    kenv::wake_class(POLL_CLASS, 1);
    Ok(())
}

/// poll(2): `(events, change counter)`.
pub fn dev_poll(open_id: u32) -> (u32, u64) {
    let g = CONNS.lock();
    match conn_by_open(&g, open_id).and_then(|i| g[i].as_ref()) {
        Some(c) => (4 | if !c.pending.is_empty() { 1 } else { 0 } | if c.dead { 8 } else { 0 }, c.seq),
        None => (8, 0),
    }
}

/// Last close of a device open: the daemon is gone.
pub fn dev_close(open_id: u32) { abort(open_id); }

#[cfg(feature = "kernel")]
fn dev_handle(msg: &Message, _caller: u32, _port: u32) -> Message {
    let open_id = arg(msg, 4) as u32;
    match msg.tag {
        vfs_server::VFS_OPEN => { dev_open(open_id); reply(0) }
        vfs_server::VFS_READ => reply(dev_read(open_id, arg(msg, 1) as usize as *mut u8, arg(msg, 2) as usize)),
        vfs_server::VFS_WRITE => reply(dev_write(open_id, arg(msg, 1) as usize as *const u8, arg(msg, 2) as usize)),
        vfs_server::VFS_POLL => {
            let (ev, seq) = dev_poll(open_id);
            let mut m = Message::empty();
            m.data[0..8].copy_from_slice(&(ev as u64).to_le_bytes());
            m.data[8..16].copy_from_slice(&seq.to_le_bytes());
            m
        }
        vfs_server::VFS_CLOSE => { dev_close(arg(msg, 1) as u32); reply(0) }
        _ => reply(-25),
    }
}

/// What a reply was.
enum Got {
    /// Its caller waits.
    Wake,
    /// Its caller went away on a signal or never waited: the request, and the error or the answer.
    Left(Req, Result<Vec<u8>, i32>),
    Nothing,
    /// INIT failed, the connection is over: the requests it had, for `give_back`.
    Dead(Vec<Req>),
    /// There is no such request, or not any more.
    Unknown,
}

/// Handle one reply: `err` and `body` answer request `unique`.
fn process_reply(cn: &mut Conn, unique: u64, err: i32, body: Vec<u8>) -> Got {
    let Some(i) = cn.inflight.iter().position(|e| e.unique == unique) else { return Got::Unknown };
    if cn.inflight[i].op == INIT {
        cn.inflight.remove(i);
        if err != 0 || u32_at(&body, 0) != 7 { return Got::Dead(cn.end()); }
        let minor = u32_at(&body, 4);
        let flags = if body.len() >= 16 { u32_at(&body, 12) & WANT_FLAGS } else { 0 };
        let flags2 = if flags & F_INIT_EXT != 0 && body.len() >= 36 { u32_at(&body, 32) & WANT_FLAGS2 } else { 0 };
        let mw = if body.len() >= 24 { u32_at(&body, 20) } else { 0 };
        let mp = if body.len() >= 30 && flags & F_MAX_PAGES != 0 { u16::from_le_bytes([body[28], body[29]]) as u32 } else { 0 };
        let cap = if mp >= 256 { 1u32 << 20 } else { 1 << 17 };
        cn.max_write = if mw == 0 { 4096 } else { mw.min(cap) };
        cn.init = transport::InitInfo { done: true, minor, flags, flags2, max_write: cn.max_write, max_pages: mp,
                                        time_gran: if body.len() >= 28 { u32_at(&body, 24) } else { 0 } };
        cn.init_done = true;
        return Got::Wake;
    }
    match cn.inflight[i].who {
        Who::Nobody => { cn.inflight.remove(i); return Got::Nothing; }
        Who::Left => {
            cn.nleft -= 1;
            cn.nreplies += 1;
            return Got::Left(cn.inflight.remove(i), if err < 0 { Err(err) } else { Ok(body) });
        }
        Who::Caller => {}
    }
    // A second answer before the caller took the first one.
    if cn.replies.iter().any(|r| r.0 == unique) { return Got::Unknown; }
    cn.nreplies += 1;
    cn.replies.push((unique, err, body));
    Got::Wake
}

/// Abort the connection of device open `open_id` (daemon closed or died).
fn abort(open_id: u32) {
    let g = CONNS.lock();
    let Some(ci) = conn_by_open(&g, open_id) else { return };
    drop(g);
    abort_g(ci, open_id);
}

/// [`abort`] of the connection `ci` (generation `open_id`), whose daemon may be alive: it reads ENODEV from now on.
pub(crate) fn abort_g(ci: usize, open_id: u32) {
    let mut g = CONNS.lock();
    let Some(cn) = conn_g(&mut g, ci, Some(open_id)) else { return };
    let reqs = cn.end();
    let fsx = cn.fsx.clone();
    if !cn.mounted { g[ci] = None; }
    drop(g);
    give_back(fsx, reqs);
    kenv::wake_poll();
}

/// umount(2) with MNT_FORCE of the FUSE mount on `port`, before it is known whether it is busy (Linux `fuse_umount_begin`).
#[cfg(feature = "kernel")]
pub fn umount_begin(port: u32) {
    let c = CONNS.lock().iter().enumerate().find_map(|(i, c)| c.as_ref().filter(|c| c.live && c.port == port).map(|c| (i, c.open_id)));
    if let Some((ci, id)) = c { abort_g(ci, id); }
}

/// `reqs` of a connection that is over: what was held for the requests nobody waits for goes back.
fn give_back(fsx: Option<Arc<fs::FuseFs>>, reqs: Vec<Req>) {
    if let Some(f) = fsx { for r in reqs.iter().filter(|r| r.who == Who::Left) { f.answered(r.op, r.held, r.unique, Err(ENOTCONN)); } }
}

// ── Mount ────────────────────────────────────────────────────────────────────

/// Parsed `mount(2)` data string.
pub struct MountOpts { pub fd: i32, pub rootmode: u32, pub user_id: u32, pub group_id: u32, pub allow_other: bool, pub default_permissions: bool, pub fscore: Option<bool> }

pub fn parse_opts(s: &str) -> Option<MountOpts> {
    let mut o = MountOpts { fd: -1, rootmode: 0o40000, user_id: 0, group_id: 0, allow_other: false, default_permissions: false, fscore: None };
    for kv in s.split(',') {
        let (k, v) = match kv.split_once('=') { Some((k, v)) => (k, v), None => (kv, "") };
        match k {
            "fd" => o.fd = v.parse().ok()?,
            "rootmode" => o.rootmode = u32::from_str_radix(v, 8).ok()?,
            "user_id" => o.user_id = v.parse().ok()?,
            "group_id" => o.group_id = v.parse().ok()?,
            "allow_other" => o.allow_other = true,
            "default_permissions" => o.default_permissions = true,
            "fscore" => o.fscore = Some(v != "0"),
            _ => {}
        }
    }
    if o.fd < 0 { None } else { Some(o) }
}

/// Attach the daemon's device open `open_id` to a new mount (`prefix`, kernel `port`; the module
/// build has neither): queues INIT first. Returns the connection slot.
fn attach(open_id: u32, prefix: &'static str, port: u32, o: &MountOpts, rdonly: bool) -> Result<usize, i32> {
    let mut g = CONNS.lock();
    let ci = conn_by_open(&g, open_id).ok_or(-22)?;
    let cn = conn_mut(&mut g, ci).unwrap();
    if cn.mounted || cn.dead { return Err(-22); }
    if o.rootmode & S_IFMT != S_IFDIR { return Err(-22); }
    cn.mounted = true; cn.port = port; cn.prefix = prefix;
    cn.uid = o.user_id; cn.gid = o.group_id; cn.allow_other = o.allow_other; cn.rdonly = rdonly;
    // INIT goes first on the queue.
    let mut init = Vec::new();
    init.extend_from_slice(&7u32.to_le_bytes());
    init.extend_from_slice(&KERNEL_MINOR.to_le_bytes());
    init.extend_from_slice(&(128u32 * 1024).to_le_bytes());
    init.extend_from_slice(&WANT_FLAGS.to_le_bytes());
    init.extend_from_slice(&WANT_FLAGS2.to_le_bytes());
    init.extend_from_slice(&[0u8; 44]);
    let u = cn.next_unique; cn.next_unique += 2;
    cn.inflight.push(Req { unique: u, op: INIT, who: Who::Nobody, held: [0; 2], uid: None });
    cn.pending.push_back(build(INIT, u, 0, &Cr { uid: 0, gid: 0, pid: 0 }, &[&init]));
    cn.seq += 1;
    cn.default_perms = o.default_permissions;
    Ok(ci)
}

/// Queue DESTROY and give the daemon a bounded time to take it: a daemon that does not answer must not wedge umount. The
/// daemon of a `fuseblk` mount writes its device then: umount waits for the answer, as on Linux, or for SIGKILL.
fn send_destroy_wait(ci: usize, open_id: Option<u32>) {
    let c = Cr { uid: 0, gid: 0, pid: 0 };
    #[cfg(feature = "kernel")]
    let blk = conn_g(&mut CONNS.lock(), ci, open_id).map_or(false, |cn| cn.dev.is_some());
    #[cfg(not(feature = "kernel"))]
    let blk = false;
    {
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, ci, open_id) else { return };
        let u = cn.next_unique; cn.next_unique += 2;
        cn.inflight.push(Req { unique: u, op: DESTROY, who: Who::Nobody, held: [0; 2], uid: None });
        cn.pending.push_back(build(DESTROY, u, 0, &c, &[]));
        cn.seq += 1;
    }
    kenv::wake_poll();
    let end = kenv::monotonic_ns() + 300_000_000;
    loop {
        let done = { let mut g = CONNS.lock(); match conn_g(&mut g, ci, open_id) { Some(cn) => cn.dead || if blk { !cn.inflight.iter().any(|e| e.op == DESTROY) } else { cn.pending.is_empty() && cn.inflight.is_empty() }, None => true } };
        if done || if blk { kenv::fatal() } else { kenv::monotonic_ns() > end } { break; }
        kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
        kenv::poll_commit();
    }
}

/// The mount on connection `ci` (generation `open_id`) goes away (module build; the kernel already
/// forgot the nodes): DESTROY, then the connection is free for the daemon's close to reap.
#[cfg(feature = "module")]
pub(crate) fn conn_destroy(ci: usize, open_id: u32) {
    let _stay = kenv::MustFinish::new();
    let alive = { let mut g = CONNS.lock(); conn_g(&mut g, ci, Some(open_id)).map_or(false, |c| !c.dead) };
    if alive { send_destroy_wait(ci, Some(open_id)); }
    let mut g = CONNS.lock();
    if let Some(cn) = conn_g(&mut g, ci, Some(open_id)) {
        cn.fsx = None;
        cn.mounted = false;
        cn.files.clear();
        if cn.dead { g[ci] = None; }
    }
}

/// Module build: attach device open `open_id` and build the file system the kernel serves.
#[cfg(feature = "module")]
pub fn mod_mount(open_id: u32, o: &MountOpts, rdonly: bool) -> Result<Arc<fs::FuseFs>, i32> {
    let ci = attach(open_id, "", 0, o, rdonly)?;
    let cfg = fs::FuseCfg {
        default_perms: o.default_permissions, readdirplus: true,
        owner: if o.allow_other { None } else { Some((o.user_id, o.group_id)) },
    };
    let fsx = Arc::new(fs::FuseFs::new(Arc::new(transport::DevTransport { ci, open_id }), cfg));
    let mut g = CONNS.lock();
    if let Some(cn) = conn_mut(&mut g, ci) { cn.fsx = Some(fsx.clone()); }
    Ok(fsx)
}

/// Drop every connection (module unload: nothing is open or mounted by then).
#[cfg(feature = "module")]
pub fn mod_reset() { let mut g = CONNS.lock(); g.clear(); g.shrink_to_fit(); }

/// Does a `fuseblk` mount claim block device `dev`?
#[cfg(feature = "kernel")]
pub fn dev_mounted(dev: usize) -> bool { CONNS.lock().iter().flatten().any(|c| c.dev == Some(dev)) }

/// Attach the daemon's device open `open_id` to a new mount at `prefix`. `dev`: the block device it claims (`fuseblk`;
/// EBUSY when another FUSE mount has it).
#[cfg(feature = "kernel")]
pub fn mount(open_id: u32, prefix: &'static str, source: &'static str, fstype: &'static str,
             o: &MountOpts, fl: vfs_server::MountFlags, dev: Option<usize>, made: &dyn Fn(u32)) -> isize {
    let rdonly = fl.rdonly;
    let slot = match vfs_server::mount_slot() { Ok(s) => s, Err(e) => return e as isize };
    let room = if o.fscore.unwrap_or_else(|| FSCORE_ON.load(Ordering::Relaxed)) {
        match fscore::serve::Room::take() { Ok(r) => Some(r), Err(e) => return e as isize }
    } else { None };
    let Some(p) = port::create(0) else { return -12 };
    if dev.is_some() {
        let mut g = CONNS.lock();
        let busy = g.iter().flatten().any(|c| c.dev == dev);
        match conn_by_open(&g, open_id).and_then(|i| conn_mut(&mut g, i)) {
            Some(c) if !busy && !c.mounted => c.dev = dev,
            _ => { drop(g); port::close(p); return if busy { -16 } else { -22 }; }
        }
    }
    let ci = match attach(open_id, prefix, p, o, rdonly) { Ok(ci) => ci, Err(e) => {
        if dev.is_some() { let mut g = CONNS.lock(); if let Some(c) = conn_by_open(&g, open_id).and_then(|i| conn_mut(&mut g, i)) { c.dev = None; } }
        port::close(p);
        return e as isize;
    } };
    port::register_kernel_handler(p, ops::dispatch);
    if let Some(room) = room {
        let cfg = fs::FuseCfg { default_perms: o.default_permissions, readdirplus: true, owner: None };
        let fsx = Arc::new(fs::FuseFs::new(Arc::new(transport::DevTransport { ci, open_id }), cfg));
        let sv = fscore::serve::Serve::in_room(room, fsx.clone(), prefix);
        if rdonly { sv.set_ro(true); } // a state of the mount, not of the file system: a remount can end it
        fsx.bind(Arc::downgrade(&sv));
        fsx.set_port(p);
        fscore::serve::register(p, sv.clone());
        let mut g = CONNS.lock();
        if let Some(cn) = conn_mut(&mut g, ci) { cn.serve = Some(sv); cn.fsx = Some(fsx); }
    }
    vfs_server::register_mount(slot, prefix, p, source, fstype, fl);
    made(p);
    if let Some(sb) = vfs_server::mount_sb_by_port(p) { fscore::fast::attach(p, sb, &FUSE_FAST); }
    if let Some(cn) = conn_mut(&mut CONNS.lock(), ci) { cn.live = true; }
    kenv::wake_poll();
    0
}

/// remount of the FUSE mount on `port` as read-only or read-write (Linux: the daemon isn't told, the kernel stops sending changes).
/// Read-only: EBUSY with a file open for writing or a change the daemon doesn't answer; what is dirty goes to the daemon first.
#[cfg(feature = "kernel")]
pub fn remount(port: u32, ro: bool) -> isize {
    let sv = {
        let mut g = CONNS.lock();
        let Some(cn) = g.iter_mut().flatten().find(|c| c.live && c.port == port) else { return -22 };
        match &cn.serve {
            Some(sv) => sv.clone(),
            None => { // the old request path (`fscore=0`) doesn't record how a file was opened: any open one counts
                if ro && !cn.rdonly && cn.files.iter().flatten().any(|f| !f.dir) { return -16; }
                cn.rdonly = ro;
                drop(g);
                vfs_server::set_mount_rdonly_by_port(port, ro);
                return 0;
            }
        }
    };
    if ro { if let Err(e) = sv.prepare_ro() { return e.neg() as isize; } } else { sv.set_ro(false); }
    vfs_server::set_mount_rdonly_by_port(port, ro);
    0
}

/// A mount that has left the tree. Its connection keeps its place until [`Gone::finish`], and open files go on working.
#[cfg(feature = "kernel")]
#[derive(Clone, Copy)]
pub struct Gone { ci: usize, open_id: u32, pub port: u32 }

/// While it is there, a killed caller runs on: the mount has left the tree, the rest must follow.
#[cfg(feature = "kernel")]
pub struct Stay(#[allow(dead_code)] kenv::MustFinish);

/// umount(2) of the FUSE mount at `prefix`: takes it out of the tree. The caller runs [`Gone::finish`], for a lazy umount when no
/// file is open or mapped any more; true: that has to wait for the daemon, so not in the calling task.
/// Written pages the daemon does not have yet: plain, wait for it (SIGKILL: EINTR and the mount stays); `lazy` (MNT_DETACH), the only
/// thing that takes a mount in use away, `finish` waits for it. MNT_FORCE has aborted the connection before (`umount_begin`).
#[cfg(feature = "kernel")]
pub fn unmount(prefix: &str, lazy: bool) -> Result<(Gone, bool, Stay), i32> {
    use fscore::SuperOps;
    fn used(cn: &Conn) -> bool { cn.files.iter().any(|f| f.is_some()) || cn.serve.as_ref().map_or(false, |s| s.open_files() > 0) }
    // Several mounts may stand on `prefix`: the one on top when this begins is the one that goes, or none.
    let Some(port) = vfs_server::top_mount_at(prefix).map(|e| e.port) else { return Err(-22) };
    // Of several umounts at once one takes the mount (`live`); for the others there is none any more. The connection's place can be
    // free or another one's after each time the lock is let go, so it is looked up with its open.
    let (gone, fsx, blk) = {
        let g = CONNS.lock();
        let Some((ci, cn)) = g.iter().enumerate().find_map(|(i, c)| c.as_ref().filter(|c| c.live && c.port == port && c.prefix == prefix).map(|c| (i, c))) else { return Err(-22) };
        if !lazy && used(cn) { return Err(-16); }
        (Gone { ci, open_id: cn.open_id, port: cn.port }, cn.fsx.clone().filter(|_| !cn.dead), cn.dev.is_some())
    };
    let mut later = false;
    if let Some(f) = fsx {
        if lazy { later = f.sync_fs(false) == Err(fscore::EAGAIN) || blk; }
        else if f.sync_fs(true) == Err(fscore::Errno(4)) { return Err(-4); }
    }
    let stay = Stay(kenv::MustFinish::new());
    {
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, gone.ci, Some(gone.open_id)).filter(|c| c.live) else { return Err(-22) };
        if !lazy && used(cn) { return Err(-16); } // opened while this waited
        cn.live = false;
    }
    vfs_server::unregister_mount_keep_fast(prefix, gone.port);
    Ok((gone, later, stay))
}

#[cfg(feature = "kernel")]
impl Gone {
    /// Is a file open?
    pub fn used(&self) -> bool {
        let mut g = CONNS.lock();
        conn_g(&mut g, self.ci, Some(self.open_id)).map_or(false, |cn| cn.files.iter().any(|f| f.is_some()) || cn.serve.as_ref().map_or(false, |s| s.open_files() > 0))
    }
    /// Write back what is left, tell the daemon, free everything. An abort of the connection ends every wait here.
    pub fn finish(self) {
        use fscore::SuperOps;
        let _stay = kenv::MustFinish::new();
        let (ci, id, p) = (self.ci, self.open_id, self.port);
        let (alive, fsx) = {
            let mut g = CONNS.lock();
            let Some(cn) = conn_g(&mut g, ci, Some(id)) else { return };
            (!cn.dead, cn.fsx.clone())
        };
        if alive {
            if let Some(f) = fsx { let _ = f.sync_fs(true); }
            // Every node the server was told about is FORGOTten (exact counts, BATCH_FORGET) before DESTROY.
            let sv = { let mut g = CONNS.lock(); conn_g(&mut g, ci, Some(id)).and_then(|c| c.serve.clone()) };
            if let Some(sv) = sv { sv.drop_caches(); }
            send_destroy_wait(ci, Some(id));
        }
        fscore::fast::detach(p);
        port::close(p);
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, ci, Some(id)) else { return };
        if let Some(sv) = cn.serve.take() { fscore::serve::unregister(p); sv.shutdown(); }
        let fsx = cn.fsx.take();
        cn.mounted = false;
        cn.dev = None;
        cn.files.clear();
        let drop_it = cn.dead;
        if drop_it { g[ci] = None; }
        drop(g);
        if let Some(x) = fsx { x.pc_shutdown(); }
    }
}
