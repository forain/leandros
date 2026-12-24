//! AF_UNIX SOCK_DGRAM sockets that are not a socketpair: bind()+recvfrom()
//! servers (syslogd on /dev/log, $NOTIFY_SOCKET) and the unconnected or
//! connect()ed senders that talk to them.
//!
//! A bound datagram socket owns an `Inbox` keyed by its `BoundPath::sock_id`
//! (never reused, so no ABA). Every sender pushes a `DgMsg` carrying its own
//! name, credentials and any SCM_RIGHTS fds. A socketpair keeps its
//! `UnixConn` rings and is untouched; so are stream and seqpacket sockets.
//!
//! Lock rule: `UNIX_INBOX` is a leaf. Nothing else is locked under it, and
//! `xfer_drop` and wakes run after it is released.

use super::*;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

/// Linux `max_dgram_qlen`: the 11th message fits, the 12th is EAGAIN.
const DGRAM_QLEN: usize = 10;

pub(super) struct DgMsg {
    /// ofd of the sending socket: its wmem is charged until this is consumed.
    pub sender: u32,
    /// The [`Wmem`] it is charged to; set when it is queued.
    pub wmem: u64,
    pub data: Vec<u8>,
    /// The sender's bound name as getsockname reports it; empty = unnamed.
    pub from: Vec<u8>,
    /// The sender, or none: nobody asked for it when this was sent.
    pub cred: Option<Ucred>,
    pub fds: FdBatch,
}

struct Inbox {
    q: VecDeque<DgMsg>,
    seq: u64,
    /// Edge counter of the senders that are connected to it: every message that is taken makes room. Each inbox starts at a
    /// number of its own, so that a sender sees an edge too when the inbox goes away or it connects to another.
    room: u64,
    /// `sock_id` this socket is connected to (0 = none): the only sender
    /// allowed to reach it (Linux `unix_may_send`).
    peer: u64,
    shut_rd: bool,
    /// SO_PASSCRED of this socket: what is sent to it names its sender.
    passcred: bool,
}

static UNIX_INBOX: Mutex<BTreeMap<u64, Inbox>> = Mutex::new(BTreeMap::new());
static ROOM_NEXT: AtomicU64 = AtomicU64::new(1);
static AUTOBIND_NEXT: AtomicU32 = AtomicU32::new(1);

/// Key of "the inbox of `sid` became readable".
pub(super) fn rd_key(sid: u64) -> u64 { sched::poll_key(sched::poll_class::UNIX_DG, sid as u32) }
/// Key of "the inbox of `sid` freed space or died".
pub(super) fn wr_key(sid: u64) -> u64 { sched::poll_key(sched::poll_class::UNIX_DGW, sid as u32) }

/// Key of "a datagram charged to sender `ofd` was consumed or dropped".
pub(super) fn snd_key(ofd: u32) -> u64 { sched::poll_key(sched::poll_class::UNIX_DGS, ofd) }

/// What a sending socket has queued in other sockets' inboxes (Linux sk_wmem_alloc), bounded by its SO_SNDBUF.
struct Wmem {
    /// Its own name: a message of a socket that is closed must not be counted for the next one with its ofd.
    id: u64,
    /// Data and `DGRAM_OVERHEAD` of each message.
    used: usize,
    /// Edge counter: a message was taken, or the send buffer has another size.
    edge: u64,
}

/// By ofd, from the first send to the last close. A leaf lock: `push` takes it under `UNIX_INBOX`.
static DG_WMEM: Mutex<BTreeMap<u32, Wmem>> = Mutex::new(BTreeMap::new());

/// Charge `n` to `ofd` unless `limit` is reached already (Linux sock_alloc_send_pskb: the last message may go over it, so that
/// a send does not fail for its length where poll said that there is room). The id to release it with.
fn wmem_charge(ofd: u32, n: usize, limit: usize) -> Option<u64> {
    let mut m = DG_WMEM.lock();
    let w = m.entry(ofd).or_insert_with(|| Wmem { id: ROOM_NEXT.fetch_add(1, Ordering::Relaxed), used: 0, edge: 0 });
    if w.used >= limit { return None; }
    w.used += n;
    Some(w.id)
}

/// Linux unix_writable: a sender polls writable while at most a quarter of its send buffer is in use.
fn wmem_ok(used: usize, limit: usize) -> bool { used * 4 <= limit }

fn wmem_release(ofd: u32, id: u64, n: usize) {
    let limit = unix_sndbuf(ofd);
    let ok = {
        let mut m = DG_WMEM.lock();
        let Some(w) = m.get_mut(&ofd).filter(|w| w.id == id) else { return };
        w.used = w.used.saturating_sub(n);
        w.edge = w.edge.wrapping_add(1);
        wmem_ok(w.used, limit)
    };
    sched::wake_poll_key(snd_key(ofd));
    // The key of its pollers.
    if ok { sched::wake_poll_key(sock_state_key(ofd)); }
}

/// SO_SNDBUF of `ofd` was set: there may be room now.
pub(super) fn sndbuf_set(ofd: u32) {
    let Some(()) = DG_WMEM.lock().get_mut(&ofd).map(|w| w.edge = w.edge.wrapping_add(1)) else { return };
    sched::wake_poll_key(snd_key(ofd));
    sched::wake_poll_key(sock_state_key(ofd));
}

/// Description `ofd` is gone, or new.
pub(super) fn closed(ofd: u32) { DG_WMEM.lock().remove(&ofd); }

/// The entry of `fd` when it is an AF_UNIX SOCK_DGRAM socket that is not a
/// socketpair end: state `Unbound` or `UnixListening` (bound).
pub(super) fn dg_entry(pid: u32, fd: usize) -> Option<SockEntry> {
    let e = sock_entry(pid, fd)?;
    if e.domain as usize != AF_UNIX || e.sock_type & 0xf != SOCK_DGRAM as u8 { return None; }
    match e.state {
        SockState::Unbound { .. } | SockState::UnixListening { .. } => Some(e),
        _ => None,
    }
}

pub(super) fn sid_of(bound_idx: usize) -> u64 {
    let b = BOUND_PATHS.lock();
    b.get(bound_idx).filter(|b| b.in_use).map_or(0, |b| b.sock_id)
}

fn bound_name(bp: &BoundPath) -> Vec<u8> {
    let len = if bp.is_abstract { bp.path_len }
              else { bp.path[..bp.path_len].iter().position(|&b| b == 0).unwrap_or(bp.path_len) };
    bp.path[..len].to_vec() // bounded: PATH_MAX of a socket address
}

/// `(sock_id, name)` of this socket's own address; `(0, empty)` when unbound.
fn my_name(e: &SockEntry) -> (u64, Vec<u8>) {
    let SockState::UnixListening { bound_idx } = e.state else { return (0, Vec::new()) };
    let b = BOUND_PATHS.lock();
    match b.get(bound_idx).filter(|b| b.in_use) {
        Some(bp) => (bp.sock_id, bound_name(bp)),
        None => (0, Vec::new()),
    }
}

fn name_of_sid(sid: u64) -> Option<Vec<u8>> {
    let b = BOUND_PATHS.lock();
    b.iter().find(|b| b.in_use && b.sock_id == sid).map(bound_name)
}

pub(super) fn create(sid: u64, peer: u64) {
    UNIX_INBOX.lock().insert(sid, Inbox { q: VecDeque::new(), seq: 0, room: ROOM_NEXT.fetch_add(1, Ordering::Relaxed) << 32, peer, shut_rd: false, passcred: false });
}

/// SO_PASSCRED of the bound socket `sid` is `on`.
pub(super) fn set_passcred(sid: u64, on: bool) {
    if let Some(ib) = UNIX_INBOX.lock().get_mut(&sid) { ib.passcred = on; }
}

/// Messages that nobody will read, already `unqueued`: their senders have the room again. No lock held.
fn drop_queue(q: VecDeque<DgMsg>) {
    for m in q {
        wmem_release(m.sender, m.wmem, m.data.len() + DGRAM_OVERHEAD);
        fds_release(m.fds);
    }
}

/// The last reference to the address went away: drop the queue (and the fds
/// it holds) and wake everything parked on it.
pub(super) fn destroy(sid: u64) {
    let ib = {
        let mut m = UNIX_INBOX.lock();
        let mut ib = m.remove(&sid);
        for d in ib.iter_mut().flat_map(|ib| ib.q.iter_mut()) { d.fds.unqueued(); }
        ib
    };
    if let Some(ib) = ib {
        drop_queue(ib.q);
        sched::wake_poll_key(rd_key(sid));
        sched::wake_poll_key(wr_key(sid));
    }
}

/// Is the inbox `dst` full for the socket `me` (0: not bound)? Its length counts, as on Linux; what the messages hold is the
/// matter of their senders. Two sockets that are connected to each other, and one that sends to itself, know no such limit.
fn is_full(ib: &Inbox, dst: u64, me: u64) -> bool {
    ib.q.len() > DGRAM_QLEN && (me == 0 || (me != dst && ib.peer != me))
}

/// Queue `msg` for `dst`. Errors hand the message back (the caller drops
/// its fds with no lock held).
/// Queue `msg` for `dst`. Unless `named`, the sender's credentials stay with it only if the receiver asks for them now
/// (Linux maybe_add_creds).
fn push(my_sid: u64, dst: u64, mut msg: DgMsg, named: bool) -> Result<usize, (i32, DgMsg)> {
    let n = msg.data.len();
    let sender = msg.sender;
    let limit = unix_sndbuf(sender); // takes the options lock: before UNIX_INBOX
    let mut m = UNIX_INBOX.lock();
    let Some(ib) = m.get_mut(&dst) else { return Err((-111, msg)) };
    if ib.peer != 0 && ib.peer != my_sid { return Err((-1, msg)); }
    if ib.shut_rd { return Err((-32, msg)); }
    if is_full(ib, dst, my_sid) { return Err((-11, msg)); }
    // The sender's own budget (Linux sk_wmem_alloc vs sk_sndbuf). Taken under
    // the inbox lock so a failed push never leaves a charge: the two locks
    // are leaves, DG_WMEM is only ever the inner one here.
    let Some(id) = wmem_charge(sender, n + DGRAM_OVERHEAD, limit) else { return Err((-11, msg)) };
    msg.wmem = id;
    if !named && !ib.passcred { msg.cred = None; }
    ib.seq = ib.seq.wrapping_add(1);
    msg.fds = msg.fds.queued();
    ib.q.push_back(msg);
    drop(m);
    sched::wake_poll_key(rd_key(dst));
    Ok(n)
}

pub(super) enum Pop { Msg(DgMsg), Empty { shut: bool }, Gone }

pub(super) fn pop(sid: u64, peek: bool) -> Pop {
    let mut m = UNIX_INBOX.lock();
    let Some(ib) = m.get_mut(&sid) else { return Pop::Gone };
    if peek {
        return match ib.q.front() {
            Some(h) => Pop::Msg(DgMsg { sender: h.sender, wmem: h.wmem, data: h.data.clone(), from: h.from.clone(), cred: h.cred, fds: FdBatch(None) }),
            None => Pop::Empty { shut: ib.shut_rd },
        };
    }
    match ib.q.pop_front() {
        Some(mut h) => {
            h.fds.unqueued();
            ib.seq = ib.seq.wrapping_add(1);
            ib.room = ib.room.wrapping_add(1);
            drop(m);
            wmem_release(h.sender, h.wmem, h.data.len() + DGRAM_OVERHEAD);
            sched::wake_poll_key(wr_key(sid));
            Pop::Msg(h)
        }
        None => Pop::Empty { shut: ib.shut_rd },
    }
}

/// Length of the head datagram (FIONREAD).
pub(super) fn head_len(sid: u64) -> usize {
    UNIX_INBOX.lock().get(&sid).and_then(|ib| ib.q.front().map(|m| m.data.len())).unwrap_or(0)
}

/// The bound socket `sid` has another peer (0: none). What waits in its queue came by the rules of the old one, if it had one,
/// and goes (Linux unix_dgram_disconnected). The inbox knows the old peer, the options may have forgotten it. `only`: unless
/// the peer is this one, nothing happens (0: any).
fn set_peer(sid: u64, peer: u64, only: u64) {
    let q = {
        let mut m = UNIX_INBOX.lock();
        let Some(ib) = m.get_mut(&sid).filter(|ib| only == 0 || ib.peer == only) else { return };
        let old = core::mem::replace(&mut ib.peer, peer);
        if old == 0 || old == peer || ib.q.is_empty() { return; }
        ib.seq = ib.seq.wrapping_add(1);
        ib.room = ib.room.wrapping_add(1);
        for d in ib.q.iter_mut() { d.fds.unqueued(); }
        core::mem::take(&mut ib.q)
    };
    drop_queue(q);
    sched::wake_poll_key(wr_key(sid));
}

/// The options of `ofd` name another peer than before: whoever waits for room in the old one looks again.
fn peer_moved(ofd: u32) { sched::wake_poll_key(sock_state_key(ofd)); }

/// Poll answer of a datagram socket (`sid` = its bound id, 0 when unbound).
pub(super) fn poll(sid: u64, ofd: u32) -> (u64, Option<u64>, Option<sched::PollTag>) {
    // Its own send buffer, before the options: `sndbuf_set` counts after the new size is there. `wmem_release` wakes the first
    // key below.
    let (used, edge) = DG_WMEM.lock().get(&ofd).map_or((0, 0), |w| (w.used, w.edge));
    let o = sock_opts(ofd);
    // Both inboxes with their counters in one look, and the shutdown bits as part of the counter.
    let (nonempty, shut, peer_full, seq) = {
        let m = UNIX_INBOX.lock();
        let (nonempty, seq, shut) = if sid == 0 { (false, 0, false) }
            else { m.get(&sid).map_or((false, 0, true), |ib| (!ib.q.is_empty(), ib.seq, ib.shut_rd)) };
        let (full, room) = if o.dg_peer == 0 { (false, 0) } else { m.get(&o.dg_peer).map_or((false, 0), |ib| (is_full(ib, o.dg_peer, sid), ib.room)) };
        (nonempty, shut, full, shut_edge(seq.wrapping_add(room), o.shut))
    };
    let seq = seq.wrapping_add(edge);
    let limit = if o.sndbuf == 0 { UNIX_SNDBUF_DEFAULT } else { o.sndbuf } as usize;
    let mut ev = 0u64;
    if nonempty || o.shut & SHUT_RD_BIT != 0 || (sid != 0 && shut) { ev |= POLLIN; }
    if !peer_full && wmem_ok(used, limit) { ev |= POLLOUT; }
    if o.shut & (SHUT_RD_BIT | SHUT_WR_BIT) == (SHUT_RD_BIT | SHUT_WR_BIT) { ev |= POLLHUP; }
    let mut keys = alloc::vec![sock_state_key(ofd)];
    if sid != 0 { keys.push(rd_key(sid)); }
    if o.dg_peer != 0 { keys.push(wr_key(o.dg_peer)); }
    (ev, Some(seq), Some(keys_tag(&keys)))
}

/// What a blocking call on a datagram socket parks on (`fd_wake_tag`).
pub(super) fn wake_tag(e: &SockEntry) -> sched::PollTag {
    let o = sock_opts(e.ofd);
    let mut keys = alloc::vec![sock_state_key(e.ofd), snd_key(e.ofd)];
    if let SockState::UnixListening { bound_idx } = e.state {
        let sid = sid_of(bound_idx);
        if sid != 0 { keys.push(rd_key(sid)); }
    }
    if o.dg_wait != 0 { keys.push(wr_key(o.dg_wait)); }
    if o.dg_peer != 0 && o.dg_peer != o.dg_wait { keys.push(wr_key(o.dg_peer)); }
    keys_tag(&keys)
}

/// Resolve a sockaddr_un name to `(sock_id, sock_type)` of a live bound
/// socket: an abstract name matches by bytes, a pathname goes through the VFS.
pub(super) fn resolve(pid: u32, slot: usize, ua: &UnixAddr) -> Result<(u64, u8), i32> {
    let (pbytes, path_len) = (&ua.name, ua.len);
    if path_len == 0 || path_len > PATH_MAX { return Err(-22); }
    if pbytes[0] == 0 {
        let nsid = sock_netns(pid, slot);
        let bound = BOUND_PATHS.lock();
        for bp in bound.iter() {
            if bp.in_use && bp.is_abstract && bp.netns == nsid && bp.path_len == path_len
               && bp.path[..path_len] == pbytes[..path_len] {
                return Ok((bp.sock_id, bp.sock_type));
            }
        }
        return Err(-111); // ECONNREFUSED
    }
    let name_end = pbytes[..path_len].iter().position(|&b| b == 0).unwrap_or(path_len);
    let name = &pbytes[..name_end];
    if name.is_empty() { return Err(-22); }
    // Resolved by the system call in the caller's root and mount namespace;
    // a pathname without that is not looked up.
    let Some(host) = ua.host else { return Err(-22) };
    let r = vfs::unix_resolve_node(pid, host); // sock_id (>=0) or -errno
    if r < 0 { return Err(r as i32); }
    let sock_id = r as u64;
    // The node resolved, but its socket may have since closed (Linux leaves
    // the socket file behind): ECONNREFUSED.
    let bound = BOUND_PATHS.lock();
    match bound.iter().find(|bp| bp.in_use && !bp.is_abstract && bp.sock_id == sock_id) {
        Some(bp) => Ok((sock_id, bp.sock_type)),
        None => Err(-111),
    }
}

/// bind(addrlen == 2) / SO_PASSCRED send or connect: give an unbound
/// datagram socket a fresh abstract name `\0xxxxx`.
pub(super) fn autobind(pid: u32, fd: usize) -> Result<(), i32> {
    let Some(e) = dg_entry(pid, fd) else { return Ok(()) };
    if !matches!(e.state, SockState::Unbound { .. }) { return Ok(()); }
    let Some(slot) = fd_to_slot(fd) else { return Err(-9) };
    let nsid = sock_netns(pid, slot);
    let mut pbytes = [0u8; PATH_MAX];
    let sock_id = alloc_sock_id();
    let idx = {
        let mut bound = BOUND_PATHS.lock();
        let mut tries = 0u32;
        loop {
            let c = AUTOBIND_NEXT.fetch_add(1, Ordering::Relaxed) & 0xf_ffff;
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for i in 0..5 { pbytes[1 + i] = HEX[((c >> (4 * (4 - i))) & 0xf) as usize]; }
            if !bound.iter().any(|bp| bp.in_use && bp.is_abstract && bp.netns == nsid
                                      && bp.path_len == 6 && bp.path[..6] == pbytes[..6]) { break; }
            tries += 1;
            if tries > 0x10_0000 { return Err(-98); }
        }
        let Some(idx) = bound.iter().position(|b| !b.in_use) else { return Err(-12) };
        bound[idx] = BoundPath { in_use: true, path: pbytes, path_len: 6, sock_id, shut: 0, is_abstract: true,
                                 sock_type: SOCK_DGRAM as u8, listening: false, cred: PeerId::NONE, netns: nsid, refs: 1,
                                 _owner_pid: pid, _owner_sock: slot };
        idx
    };
    create(sock_id, sock_opts(e.ofd).dg_peer);
    let ok = {
        let mut tbls = SOCK_TABLES.lock();
        match find_tbl(pid, &mut *tbls) {
            Some(t) if slot < t.socks.len() && t.socks[slot].in_use
                && matches!(t.socks[slot].state, SockState::Unbound { .. }) => {
                t.socks[slot].state = SockState::UnixListening { bound_idx: idx };
                true
            }
            _ => false,
        }
    };
    if !ok { free_bound_idx(idx); }
    Ok(())
}

pub(super) fn disconnect(pid: u32, fd: usize) -> Option<Message> {
    let e = dg_entry(pid, fd)?;
    let mut o = sock_opts(e.ofd);
    let old = core::mem::replace(&mut o.dg_peer, 0);
    set_sock_opts(e.ofd, o);
    let (sid, _) = my_name(&e);
    if sid != 0 { set_peer(sid, 0, 0); }
    if old != 0 { peer_moved(e.ofd); }
    Some(ok_reply())
}

pub(super) fn connect(pid: u32, fd: usize, e: &SockEntry, ua: &UnixAddr) -> Message {
    let Some(slot) = fd_to_slot(fd) else { return err_reply(-9) };
    if sock_opts(e.ofd).passcred {
        if let Err(er) = autobind(pid, fd) { return err_reply(er); }
    }
    let (dst, tt) = match resolve(pid, slot, ua) { Ok(v) => v, Err(er) => return err_reply(er) };
    if tt != SOCK_DGRAM as u8 { return err_reply(-91); } // EPROTOTYPE
    let me = sock_entry(pid, fd).unwrap_or_else(|| e.clone());
    let (my_sid, _) = my_name(&me);
    let their_peer = match UNIX_INBOX.lock().get(&dst) { Some(ib) => ib.peer, None => return err_reply(-111) };
    if their_peer != 0 && their_peer != my_sid { return err_reply(-1); } // EPERM
    let mut o = sock_opts(e.ofd);
    let old = core::mem::replace(&mut o.dg_peer, dst);
    set_sock_opts(e.ofd, o);
    if my_sid != 0 { set_peer(my_sid, dst, 0); }
    if old != dst { peer_moved(e.ofd); }
    ok_reply()
}

pub(super) fn getpeername(pid: u32, fd: usize, addr_ptr: usize, addrlen_ptr: usize) -> Option<Message> {
    let e = dg_entry(pid, fd)?;
    let peer = sock_opts(e.ofd).dg_peer;
    if peer == 0 { return Some(err_reply(-107)); }
    let Some(name) = name_of_sid(peer) else { return Some(err_reply(-107)) };
    Some(if put_sockaddr_un(addr_ptr, addrlen_ptr, &name) { ok_reply() } else { err_reply(-14) })
}

/// shutdown() of a datagram socket (bound or not): the UDP-style bits.
pub(super) fn shutdown(e: &SockEntry, how: usize) -> Message {
    let bits = match how { SHUT_RD => SHUT_RD_BIT, SHUT_WR => SHUT_WR_BIT, _ => SHUT_RD_BIT | SHUT_WR_BIT };
    set_shut(e.ofd, |b| b | bits);
    if bits & SHUT_RD_BIT != 0 {
        let (sid, _) = my_name(e);
        if sid != 0 {
            if let Some(ib) = UNIX_INBOX.lock().get_mut(&sid) { ib.shut_rd = true; ib.seq = ib.seq.wrapping_add(1); }
            sched::wake_poll_key(rd_key(sid));
            sched::wake_poll_key(wr_key(sid));
        }
    }
    sched::wake_poll_key(sock_state_key(e.ofd));
    ok_reply()
}

fn drop_fds(fds: Vec<XferFd>) { for x in fds { xfer_drop(x); } }

/// Send one datagram from `e`. `name`: the user sockaddr (ptr, len), if the
/// caller gave one; `ua`: the same, read by the system call.
fn send_data(pid: u32, fd: usize, e: &SockEntry, data: Vec<u8>, name: Option<(usize, usize)>,
             ua: Option<&UnixAddr>, fds: Vec<XferFd>, explicit: Option<Ucred>) -> Message {
    let ofd = e.ofd;
    let opts = sock_opts(ofd);
    if data.len() > unix_sndbuf(ofd).saturating_sub(32) || data.len() > UNIX_DGRAM_MAX {
        drop_fds(fds);
        return err_reply(-90); // EMSGSIZE
    }
    if opts.shut & SHUT_WR_BIT != 0 { drop_fds(fds); return err_reply(-32); }
    let Some(slot) = fd_to_slot(fd) else { drop_fds(fds); return err_reply(-9) };
    let mut named = false;
    let dst = match name {
        Some((ptr, len)) if ua.is_some() || (ptr != 0 && len > 0) => {
            named = true;
            let Some(ua) = ua else {
                // Too short, too long or of another family; or not readable.
                let bad = (3..=2 + PATH_MAX).contains(&len) && sched::uaccess::read_user::<u16>(ptr).is_none();
                drop_fds(fds);
                return err_reply(if bad { -14 } else { -22 });
            };
            match resolve(pid, slot, ua) {
                Ok((sid, tt)) => {
                    if tt != SOCK_DGRAM as u8 { drop_fds(fds); return err_reply(-91); }
                    sid
                }
                Err(er) => { drop_fds(fds); return err_reply(er); }
            }
        }
        _ => {
            if opts.dg_peer == 0 { drop_fds(fds); return err_reply(-107); } // ENOTCONN
            opts.dg_peer
        }
    };
    if opts.passcred {
        if let Err(er) = autobind(pid, fd) { drop_fds(fds); return err_reply(er); }
    }
    let me = sock_entry(pid, fd).unwrap_or_else(|| e.clone());
    let (my_sid, from) = my_name(&me);
    let with_cred = explicit.is_some() || opts.passcred;
    let cred = explicit.unwrap_or(Ucred { pid, uid: sched::ruid_of(pid), gid: sched::rgid_of(pid) });
    let fds = match FdBatch::new(pid, fds) {
        Ok(b) => b,
        Err((er, fds)) => { drop_fds(fds); return err_reply(er); }
    };
    match push(my_sid, dst, DgMsg { sender: ofd, wmem: 0, data, from, cred: Some(cred), fds }, with_cred) {
        Ok(n) => val_reply(n as u64),
        Err((er, m)) => {
            fds_release(m.fds);
            let mut o = sock_opts(ofd);
            if er == -11 && o.dg_wait != dst {
                o.dg_wait = dst;
                set_sock_opts(ofd, o);
            } else if er == -111 && !named && o.dg_peer == dst {
                // The connected peer is gone: forget it (Linux
                // unix_dgram_disconnected), the next send is ENOTCONN.
                o.dg_peer = 0;
                set_sock_opts(ofd, o);
                if my_sid != 0 { set_peer(my_sid, 0, dst); }
                peer_moved(ofd);
            }
            err_reply(er)
        }
    }
}

/// send/sendto on a datagram socket.
pub(super) fn send_k(pid: u32, fd: usize, e: SockEntry, buf_ptr: usize, len: usize,
                     addr_ptr: usize, addrlen: usize, kdata: Option<Vec<u8>>, ua: Option<&UnixAddr>) -> Message {
    let data = match kdata {
        Some(d) => d,
        None => {
            if len > UNIX_DGRAM_MAX { return err_reply(-90); }
            let mut d: Vec<u8> = Vec::new();
            if d.try_reserve_exact(len).is_err() { return err_reply(-105); }
            d.resize(len, 0);
            if len > 0 && !dcopy_in(&mut d, buf_ptr) { return err_reply(-14); }
            d
        }
    };
    send_data(pid, fd, &e, data, Some((addr_ptr, addrlen)), ua, Vec::new(), None)
}

/// sendmsg on a datagram socket: msg_name, the iovecs, SCM_RIGHTS and an
/// explicit SCM_CREDENTIALS.
pub(super) fn sendmsg(pid: u32, fd: usize, e: SockEntry, msghdr_ptr: usize, syn: bool,
                      one: Option<(usize, usize)>, iov_ptr: usize, iovcnt: usize,
                      ctrl: &[u8], ua: Option<&UnixAddr>) -> Message {
    let (name_ptr, name_len) = if syn { (0, 0) } else {
        let Some(p) = sched::uaccess::read_user::<usize>(msghdr_ptr) else { return err_reply(-14) };
        let Some(l) = sched::uaccess::read_user::<u32>(msghdr_ptr + 8) else { return err_reply(-14) };
        (p, l as usize)
    };
    let mut fd_nums = [0i32; SCM_MAX_FD];
    let nfd;
    let explicit;
    match parse_scm_rights(ctrl, &mut fd_nums) {
        Ok(n) => nfd = n,
        Err(er) => return err_reply(er),
    }
    match parse_scm_creds(pid, ctrl) {
        Ok(c) => explicit = c,
        Err(er) => return err_reply(er),
    }
    let data = match gather_iovs(iov_ptr, iovcnt, one, |t| t <= UNIX_DGRAM_MAX) { Ok(d) => d, Err(er) => return err_reply(er) };
    let mut batch: Vec<XferFd> = Vec::new();
    if batch.try_reserve_exact(nfd).is_err() { return err_reply(-12); }
    for i in 0..nfd {
        match xfer_export(pid, fd_nums[i] as usize) {
            Some(tf) => batch.push(tf),
            None => { drop_fds(batch); return err_reply(-9); }
        }
    }
    send_data(pid, fd, &e, data, Some((name_ptr, name_len)), ua, batch, explicit)
}

/// recv/recvfrom: the head datagram into `buf_ptr`.
pub(super) fn recv(sid: u64, buf_ptr: usize, len: usize, addr_ptr: usize, addrlen_ptr: usize,
                   flags: usize) -> Message {
    let peek = flags & MSG_PEEK != 0;
    match pop(sid, peek) {
        Pop::Msg(m) => {
            let n = m.data.len().min(len);
            if n > 0 && !dcopy_out(buf_ptr, &m.data[..n]) { fds_release(m.fds); return err_reply(-14); }
            if addr_ptr != 0 && addrlen_ptr != 0 {
                if m.from.is_empty() { wr_user(addrlen_ptr, 0u32); }
                else { put_sockaddr_un(addr_ptr, addrlen_ptr, &m.from); }
            }
            let full = m.data.len();
            fds_release(m.fds);
            val_reply((if flags & MSG_TRUNC as usize != 0 { full } else { n }) as u64)
        }
        Pop::Empty { shut: true } => val_reply(0),
        Pop::Empty { .. } => err_reply(-11),
        Pop::Gone => err_reply(-9),
    }
}

/// recvmsg: data over the iovecs, the sender's name, SCM_RIGHTS and (with
/// SO_PASSCRED) SCM_CREDENTIALS.
pub(super) fn recvmsg(pid: u32, e: &SockEntry, sid: u64, msghdr_ptr: usize, syn: bool,
                      iov_ptr: usize, iovcnt: usize, ctrl_ptr: usize, ctrl_cap: usize,
                      flags: usize) -> Message {
    let peek = flags & MSG_PEEK != 0;
    let iovs = match read_iovs(iov_ptr, iovcnt) { Ok(v) => v, Err(er) => return err_reply(er) };
    let m = match pop(sid, peek) {
        Pop::Msg(m) => m,
        Pop::Empty { shut: true } => {
            if !syn { unsafe { write_msg_tail(msghdr_ptr, 0, 0); } }
            return val_reply(0);
        }
        Pop::Empty { .. } => return err_reply(-11),
        Pop::Gone => return err_reply(-9),
    };
    let full = m.data.len();
    let mut off = 0usize;
    for &(b, l) in iovs.iter() {
        if off >= full { break; }
        let k = l.min(full - off);
        if k > 0 && !ucopy_out(b, &m.data[off..off + k]) { fds_release(m.fds); return err_reply(-14); }
        off += k;
    }
    if !syn {
        if let Some(name_ptr) = sched::uaccess::read_user::<usize>(msghdr_ptr).filter(|&p| p != 0) {
            if m.from.is_empty() { wr_user(msghdr_ptr + 8, 0u32); }
            else { put_sockaddr_un(name_ptr, msghdr_ptr + 8, &m.from); }
        }
    }
    let cred = if sock_opts(e.ofd).passcred { Some(m.cred.unwrap_or(Ucred::NOBODY)) } else { None };
    let fds = if m.fds.is_empty() { None } else { Some(m.fds.into_vec()) };
    let (ctrl_written, ctrunc) = deliver_scm(pid, fds, cred, ctrl_ptr, ctrl_cap, flags);
    let truncated = full > off;
    let mflags = (if truncated { MSG_TRUNC } else { 0 }) | (if ctrunc { MSG_CTRUNC } else { 0 });
    if !syn { unsafe { write_msg_tail(msghdr_ptr, ctrl_written, mflags); } }
    val_reply((if truncated && flags & MSG_TRUNC as usize != 0 { full } else { off }) as u64)
}

/// NET_SEND to an AF_UNIX address: only for a datagram socket.
pub(super) fn handle_send(pid: u32, msg: &Message) -> Option<Message> {
    let fd = arg(msg, 0) as usize;
    let e = dg_entry(pid, fd)?;
    Some(send_k(pid, fd, e, arg(msg, 1) as usize, arg(msg, 2) as usize,
                arg(msg, 4) as usize, arg(msg, 5) as usize, None, unix_addr_arg(msg, 6)))
}

/// NET_SENDMSG to an AF_UNIX address (a real msghdr, not a writev).
pub(super) fn handle_sendmsg(pid: u32, msg: &Message) -> Option<Message> {
    let fd = arg(msg, 0) as usize;
    let mh = arg(msg, 1) as usize;
    let e = dg_entry(pid, fd)?;
    let rd = |o: usize| sched::uaccess::read_user::<usize>(mh + o);
    let (Some(iov), Some(cnt), Some(cp), Some(cl)) = (rd(16), rd(24), rd(32), rd(40)) else {
        return Some(err_reply(-14));
    };
    if cp != 0 && cl > 0 && !sched::uaccess::user_range_ok(cp, cl) { return Some(err_reply(-14)); }
    let ctrl = match read_control(cp, cl) { Ok(c) => c, Err(er) => return Some(err_reply(er)) };
    Some(sendmsg(pid, fd, e, mh, false, None, iov, cnt, &ctrl, unix_addr_arg(msg, 6)))
}

/// The inboxes as the collector sees them, locked. Caller holds BOUND_PATHS;
/// UNIX_INBOX is the innermost lock.
pub(super) struct GcInboxes(spin::MutexGuard<'static, BTreeMap<u64, Inbox>>);

impl GcInboxes {
    pub(super) fn lock() -> Self { Self(UNIX_INBOX.lock()) }

    /// The graph nodes of the sockets queued as SCM_RIGHTS in the inbox of `sid`.
    pub(super) fn each(&self, sid: u64, f: impl FnMut(usize)) {
        if let Some(ib) = self.0.get(&sid) { ib.q.iter().flat_map(|d| d.fds.iter()).filter_map(gc_target).for_each(f); }
    }

    /// Lift the queued fds out of the inbox of `sid` (the GC found it
    /// unreachable) into `out` from `k` on; false when it is full. The
    /// datagrams stay, without their descriptors.
    pub(super) fn take(&mut self, sid: u64, out: &mut [FdBatch], k: &mut usize) -> bool {
        let Some(ib) = self.0.get_mut(&sid) else { return true };
        for d in ib.q.iter_mut().filter(|d| !d.fds.is_empty()) {
            if *k == out.len() { return false; }
            d.fds.unqueued();
            out[*k] = core::mem::take(&mut d.fds);
            *k += 1;
        }
        true
    }
}
