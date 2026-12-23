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

#[cfg_attr(not(feature = "kernel"), allow(dead_code))] // some fields are only read by the built-in server (ops.rs)
pub(crate) struct Conn {
    pub open_id: u32,
    pub mounted: bool,
    /// Registered with the VFS: an umount finds the mount from here on.
    pub live: bool,
    pub port: u32,
    pub prefix: &'static str,
    pub dead: bool,
    pub uid: u32,
    pub gid: u32,
    pub allow_other: bool,
    pub rdonly: bool,
    pub next_unique: u64,
    pub pending: VecDeque<Vec<u8>>,
    /// (unique, opcode, someone waits for the reply)
    pub inflight: Vec<(u64, u32, bool)>,
    pub replies: Vec<(u64, i32, Vec<u8>)>,
    pub wbuf: Vec<u8>,
    pub init_done: bool,
    pub max_write: u32,
    pub files: Vec<Option<OFile>>,
    pub seq: u64,
    /// Replies taken from the daemon so far (a stalled-writeback latch clears when this moves).
    pub nreplies: u64,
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
    /// An executable image is not demand-paged from a daemon.
    fn can_exec(&self) -> bool { false }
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

fn build(op: u32, unique: u64, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Vec<u8> {
    let body: usize = parts.iter().map(|p| p.len()).sum();
    let mut v = Vec::with_capacity(IN_HDR + body);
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

/// Queue a request that gets no reply (FORGET, INTERRUPT).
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
        let u = cn.next_unique; cn.next_unique += 1;
        cn.pending.push_back(build(op, u, nodeid, c, parts));
        cn.seq += 1;
    }
    kenv::wake_class(POLL_CLASS, 1);
}

/// Queue a request that wants a reply; returns its unique id.
/// Poll class of FUSE (`sched::poll_class::FUSE`): index 0 pollers of FUSE files, index 1 FUSE's own POLL traffic.
pub const POLL_CLASS: u32 = 31;

#[cfg(feature = "kernel")]
pub(crate) fn push(ci: usize, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<u64, i32> { push_g(ci, None, op, nodeid, c, parts) }

pub(crate) fn push_g(ci: usize, gen: Option<u32>, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<u64, i32> {
    let unique;
    {
        let mut g = CONNS.lock();
        let cn = conn_g(&mut g, ci, gen).ok_or(ENOTCONN)?;
        if cn.dead { return Err(ENOTCONN); }
        unique = cn.next_unique; cn.next_unique += 1;
        cn.inflight.push((unique, op, true));
        cn.pending.push_back(build(op, unique, nodeid, c, parts));
        cn.seq += 1;
    }
    // FUSE's own traffic wakes the daemon and the waiters (broadcast-mask sleepers), not the pollers of FUSE files: each of
    // those wakes would make a poller send FUSE_POLL again (a spin). Those are woken by NOTIFY_POLL and by connection death.
    kenv::wake_class(POLL_CLASS, 1);
    Ok(unique)
}

/// Park until the daemon answers `unique`. `Ok(body)` or `Err(-errno)`.
#[cfg(feature = "kernel")]
pub(crate) fn wait(ci: usize, unique: u64, c: &Cr) -> Result<Vec<u8>, i32> { wait_g(ci, None, unique, c) }

pub(crate) fn wait_g(ci: usize, gen: Option<u32>, unique: u64, c: &Cr) -> Result<Vec<u8>, i32> { wait_dl(ci, gen, unique, c, 0, false) }

/// `wait_g` with a deadline (monotonic ns; 0 = none): the request is interrupted and `-ETIMEDOUT` returned.
/// `nosig`: a pending signal does not interrupt the wait (writeback WRITEs: an interrupted flush would lose data).
pub(crate) fn wait_dl(ci: usize, gen: Option<u32>, unique: u64, c: &Cr, deadline: u64, nosig: bool) -> Result<Vec<u8>, i32> {
    loop {
        if let Some(r) = take_reply(ci, gen, unique) { return r; }
        let late = deadline != 0 && kenv::monotonic_ns() >= deadline;
        if late || (!nosig && kenv::has_signal()) {
            {
                let mut g = CONNS.lock();
                if let Some(cn) = conn_g(&mut g, ci, gen) {
                    if let Some(i) = cn.inflight.iter().position(|e| e.0 == unique) { cn.inflight[i].2 = false; }
                    cn.replies.retain(|r| r.0 != unique);
                }
            }
            post_g(ci, gen, INTERRUPT, 0, c, &[&unique.to_le_bytes()]);
            return Err(if late { -110 } else { -4 });
        }
        let mut until = kenv::monotonic_ns() + 2_000_000;
        if deadline != 0 { until = until.min(deadline); }
        kenv::poll_prepare_until(until);
        if let Some(r) = take_reply(ci, gen, unique) { kenv::poll_cancel(); return r; }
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
    let u = push(ci, op, nodeid, c, parts)?;
    wait(ci, u, c)
}

fn take_reply(ci: usize, gen: Option<u32>, unique: u64) -> Option<Result<Vec<u8>, i32>> {
    let mut g = CONNS.lock();
    let Some(cn) = conn_g(&mut g, ci, gen) else { return Some(Err(ENOTCONN)) };
    if let Some(i) = cn.replies.iter().position(|r| r.0 == unique) {
        let (_, e, d) = cn.replies.remove(i);
        cn.inflight.retain(|x| x.0 != unique);
        return Some(if e < 0 { Err(e) } else { Ok(d) });
    }
    if cn.dead {
        cn.inflight.retain(|x| x.0 != unique);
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
        allow_other: false, rdonly: false, next_unique: 1, pending: VecDeque::new(),
        inflight: Vec::new(), replies: Vec::new(), wbuf: Vec::new(), init_done: false,
        max_write: 4096, files: Vec::new(), seq: 0, nreplies: 0,
        init: transport::InitInfo::default(), default_perms: false,
        #[cfg(feature = "kernel")] serve: None,
        fsx: None,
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
    if left != 0 { return -14; }
    req.len() as i64
}

/// write(2) on the device: replies and notifications from the daemon.
pub fn dev_write(open_id: u32, buf: *const u8, count: usize) -> i64 {
    if count > (4 << 20) { return -22; }
    let mut data = alloc::vec![0u8; count];
    let left = unsafe { kenv::copy_raw(data.as_mut_ptr(), buf, count) };
    if left != 0 { return -14; }
    let mut g = CONNS.lock();
    let Some(ci) = conn_by_open(&g, open_id) else { return -19 };
    let cn = conn_mut(&mut g, ci).unwrap();
    if cn.dead { return -19; }
    cn.wbuf.extend_from_slice(&data);
    let mut woke = false;
    let mut notes: Vec<(i32, Vec<u8>)> = Vec::new();
    loop {
        if cn.wbuf.len() < OUT_HDR { break; }
        let len = u32_at(&cn.wbuf, 0) as usize;
        if len < OUT_HDR { cn.wbuf.clear(); return -22; }
        if cn.wbuf.len() < len { break; }
        let m: Vec<u8> = cn.wbuf.drain(..len).collect();
        if u64_at(&m, 8) == 0 { notes.push((u32_at(&m, 4) as i32, m[OUT_HDR..].to_vec())); continue; }
        woke |= process_reply(cn, &m);
    }
    let fsx = cn.fsx.clone();
    drop(g);
    if let Some(f) = fsx { for (code, body) in &notes { f.notify(*code, body); } }
    if woke { kenv::wake_class(POLL_CLASS, 1); }
    count as i64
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

/// Handle one reply message; true when a waiter should be woken.
fn process_reply(cn: &mut Conn, m: &[u8]) -> bool {
    let mut err = u32_at(m, 4) as i32;
    // A server error is -1..-511; anything else is a protocol violation, answered as EIO.
    if err > 0 || err <= -512 { err = -5; }
    let unique = u64_at(m, 8);
    if unique == 0 { return false; }
    let Some(i) = cn.inflight.iter().position(|e| e.0 == unique) else { return false };
    let (_, op, waited) = cn.inflight[i];
    if op == INIT {
        cn.inflight.remove(i);
        if err != 0 || u32_at(m, 16) != 7 { cn.dead = true; return true; }
        let body = &m[OUT_HDR..];
        let minor = u32_at(body, 4);
        let flags = if body.len() >= 16 { u32_at(body, 12) & WANT_FLAGS } else { 0 };
        let flags2 = if flags & F_INIT_EXT != 0 && body.len() >= 36 { u32_at(body, 32) & WANT_FLAGS2 } else { 0 };
        let mw = if body.len() >= 24 { u32_at(body, 20) } else { 0 };
        let mp = if body.len() >= 30 && flags & F_MAX_PAGES != 0 { u16::from_le_bytes([body[28], body[29]]) as u32 } else { 0 };
        let cap = if mp >= 256 { 1u32 << 20 } else { 1 << 17 };
        cn.max_write = if mw == 0 { 4096 } else { mw.min(cap) };
        cn.init = transport::InitInfo { done: true, minor, flags, flags2, max_write: cn.max_write, max_pages: mp,
                                        time_gran: if body.len() >= 28 { u32_at(body, 24) } else { 0 } };
        cn.init_done = true;
        return true;
    }
    if !waited { cn.inflight.remove(i); return false; }
    cn.nreplies += 1;
    cn.replies.push((unique, err, m[OUT_HDR..].to_vec()));
    true
}

/// Abort the connection of device open `open_id` (daemon closed or died).
fn abort(open_id: u32) {
    let mut g = CONNS.lock();
    let Some(ci) = conn_by_open(&g, open_id) else { return };
    let cn = conn_mut(&mut g, ci).unwrap();
    cn.dead = true;
    cn.pending.clear();
    if !cn.mounted { g[ci] = None; }
    drop(g);
    kenv::wake_poll();
}

/// [`abort`] of the connection `ci` (generation `open_id`), whose daemon may be alive: it reads ENODEV from now on.
pub(crate) fn abort_g(ci: usize, open_id: u32) {
    let mut g = CONNS.lock();
    let Some(cn) = conn_g(&mut g, ci, Some(open_id)) else { return };
    cn.dead = true;
    cn.pending.clear();
    drop(g);
    kenv::wake_poll();
}

/// umount(2) with MNT_FORCE of the FUSE mount on `port`, before it is known whether it is busy (Linux `fuse_umount_begin`).
#[cfg(feature = "kernel")]
pub fn umount_begin(port: u32) {
    let c = CONNS.lock().iter().enumerate().find_map(|(i, c)| c.as_ref().filter(|c| c.live && c.port == port).map(|c| (i, c.open_id)));
    if let Some((ci, id)) = c { abort_g(ci, id); }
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
    let u = cn.next_unique; cn.next_unique += 1;
    cn.inflight.push((u, INIT, false));
    cn.pending.push_back(build(INIT, u, 0, &Cr { uid: 0, gid: 0, pid: 0 }, &[&init]));
    cn.seq += 1;
    cn.default_perms = o.default_permissions;
    Ok(ci)
}

/// Queue DESTROY and give the daemon a bounded time to take it: a daemon that does not answer must not wedge umount.
fn send_destroy_wait(ci: usize, open_id: Option<u32>) {
    let c = Cr { uid: 0, gid: 0, pid: 0 };
    {
        let mut g = CONNS.lock();
        let Some(cn) = conn_g(&mut g, ci, open_id) else { return };
        let u = cn.next_unique; cn.next_unique += 1;
        cn.inflight.push((u, DESTROY, false));
        cn.pending.push_back(build(DESTROY, u, 0, &c, &[]));
        cn.seq += 1;
    }
    kenv::wake_poll();
    let end = kenv::monotonic_ns() + 300_000_000;
    loop {
        let done = { let mut g = CONNS.lock(); match conn_g(&mut g, ci, open_id) { Some(cn) => cn.dead || cn.pending.is_empty() && cn.inflight.is_empty(), None => true } };
        if done || kenv::monotonic_ns() > end { break; }
        kenv::poll_prepare_until(kenv::monotonic_ns() + 2_000_000);
        kenv::poll_commit();
    }
}

/// The mount on connection `ci` (generation `open_id`) goes away (module build; the kernel already
/// forgot the nodes): DESTROY, then the connection is free for the daemon's close to reap.
#[cfg(feature = "module")]
pub(crate) fn conn_destroy(ci: usize, open_id: u32) {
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

/// Attach the daemon's device open `open_id` to a new mount at `prefix`.
#[cfg(feature = "kernel")]
pub fn mount(open_id: u32, prefix: &'static str, source: &'static str, fstype: &'static str,
             o: &MountOpts, rdonly: bool) -> isize {
    let slot = match vfs_server::mount_slot() { Ok(s) => s, Err(e) => return e as isize };
    let Some(p) = port::create(0) else { return -12 };
    let ci = match attach(open_id, prefix, p, o, rdonly) { Ok(ci) => ci, Err(e) => { port::close(p); return e as isize; } };
    port::register_kernel_handler(p, ops::dispatch);
    if o.fscore.unwrap_or_else(|| FSCORE_ON.load(Ordering::Relaxed)) {
        let cfg = fs::FuseCfg { default_perms: o.default_permissions, readdirplus: true, owner: None };
        let fsx = Arc::new(fs::FuseFs::new(Arc::new(transport::DevTransport { ci, open_id }), cfg));
        let sv = fscore::serve::Serve::new(fsx.clone(), prefix);
        if rdonly { sv.set_ro(true); } // a state of the mount, not of the file system: a remount can end it
        fsx.bind(Arc::downgrade(&sv));
        fsx.set_port(p);
        fscore::serve::register(p, sv.clone());
        let mut g = CONNS.lock();
        if let Some(cn) = conn_mut(&mut g, ci) { cn.serve = Some(sv); cn.fsx = Some(fsx); }
    }
    vfs_server::register_mount(slot, prefix, p, source, fstype);
    vfs_server::set_mount_rdonly_by_port(p, rdonly);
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

/// umount(2) of the FUSE mount at `prefix`. `lazy`: MNT_DETACH, the only thing that takes a mount in use away.
#[cfg(feature = "kernel")]
pub fn unmount(prefix: &str, lazy: bool) -> isize {
    // Of several umounts at once one takes the mount (`live`); for the others there is none any more. The connection's place can be
    // free or another one's after each time the lock is let go, so it is looked up with its open.
    let (ci, id, alive, p) = {
        let mut g = CONNS.lock();
        let Some((ci, cn)) = g.iter_mut().enumerate().find_map(|(i, c)| c.as_mut().filter(|c| c.live && c.prefix == prefix).map(|c| (i, c))) else { return -22 };
        let busy = cn.files.iter().any(|f| f.is_some()) || cn.serve.as_ref().map_or(false, |s| s.open_files() > 0);
        if busy && !lazy { return -16; }
        cn.live = false;
        (ci, cn.open_id, !cn.dead, cn.port)
    };
    if alive {
        // Every node the server was told about is FORGOTten (exact counts, BATCH_FORGET) before DESTROY.
        let sv = { let mut g = CONNS.lock(); conn_g(&mut g, ci, Some(id)).and_then(|c| c.serve.clone()) };
        if let Some(sv) = sv { sv.drop_caches(); }
        send_destroy_wait(ci, Some(id));
    }
    vfs_server::unregister_mount(prefix, p);
    port::close(p);
    let mut g = CONNS.lock();
    let Some(cn) = conn_g(&mut g, ci, Some(id)) else { return 0 };
    if let Some(sv) = cn.serve.take() { fscore::serve::unregister(p); sv.shutdown(); }
    let fsx = cn.fsx.take();
    cn.mounted = false;
    cn.files.clear();
    let drop_it = cn.dead;
    if drop_it { g[ci] = None; }
    drop(g);
    if let Some(x) = fsx { x.pc_shutdown(); }
    0
}
