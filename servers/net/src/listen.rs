//! TCP listening sockets: a listener and its accept queue on each stack.
//!
//! smoltcp has no accept queue: a socket in LISTEN takes the first SYN for
//! its port and *becomes* that connection. With one socket per stack per
//! listener (what this server had until lane netroam), every other SYN for
//! the port got an RST — "Connection refused" — for as long as that one
//! socket was not back in LISTEN: during each handshake, until accept() took
//! a completed connection, and forever when a handshake never completed (a
//! peer that vanished after its SYN: roaming, a lossy link) or completed into
//! a state the listener's poll did not report (CLOSE-WAIT before accept).
//! The real laptop hit the "forever" case after Wi-Fi roaming: ping worked,
//! sshd's 0.0.0.0:22 answered RST, sshd never saw a connection.
//!
//! Now each listener is a [`Listen`] on every stack it listens on, held by
//! that stack (so it is read and changed under the stack lock only):
//!
//! * `arm`: a socket in LISTEN, re-armed by [`maintain`] after every daemon
//!   poll as soon as the previous one took a SYN, so a new SYN always finds
//!   one while the queue has room. Without an arm (the queue is full, no
//!   memory) the interface drops the SYN, as Linux does; it is never reset.
//! * `queue`: the sockets that took a SYN, in arrival order: handshakes in
//!   progress and completed connections waiting for accept() (ESTABLISHED or
//!   CLOSE-WAIT; both are "ready"). How many of each it holds, and which
//!   handshake goes when there are too many, is in [`listenq`](crate::listenq);
//!   a connection reset before accept() goes.
//! * The arm is kept at a higher socket slot than every queued socket of its
//!   listener: smoltcp hands a segment to the first socket (in slot order)
//!   that accepts it, and a LISTEN socket accepts any SYN, so a retransmitted
//!   SYN of a handshake in progress must reach that handshake's socket (which
//!   ignores it) and not the arm (which would start a second, conflicting
//!   handshake for the same 4-tuple).
//!
//! Which stacks: an INADDR_ANY listener is on every stack (loopback and every
//! NIC), a 127/8 one on loopback only, any other explicit address on every
//! NIC stack with that address as smoltcp's listen filter — so it follows
//! the address to whichever interface holds it, as on Linux. NIC stacks exist
//! from boot (registration is write-once) except Wi-Fi's, built once its MAC
//! is known, which adopts every registered listener (`adopt`, `latestack`);
//! so a listener needs no update when
//! an interface gains, loses or changes its address; and whatever happens to
//! its sockets (a reset on address loss, a stuck handshake) `maintain` puts a
//! LISTEN socket back.

use super::*;
use smoltcp::wire::{IpListenEndpoint, IpVersion};

pub use crate::listenq::Listen;
use crate::listenq::{maintain_one, ready_state};

/// The backlog of each listener (`listenq::backlog`), for the stacks it is
/// put on later. A leaf lock, taken under a stack lock.
///
/// With it the page of memory that the listener counts for the cgroup that called listen(2): the sockets made for it later, by
/// whoever runs the stack, count for the same one, and its number is not given to another cgroup meanwhile.
///
/// And its completed connections on all stacks (`listenq::Share`).
static BACKLOGS: Mutex<alloc::collections::BTreeMap<u32, (usize, u16, mm::memcg::Owned, alloc::sync::Arc<core::sync::atomic::AtomicUsize>)>> =
    Mutex::new(alloc::collections::BTreeMap::new());

/// listen(2) with `asked` on listener `lid` of namespace `ns`, the first one
/// (before `create_all`) or a repeated one.
pub(crate) fn set_backlog(ns: u16, lid: u32, asked: i32) {
    let max = sched::ns::netctl_find(b"core/somaxconn").map_or(4096, |k| sched::ns::netctl_get(ns, k));
    let n = crate::listenq::backlog(asked, max);
    {
        let cg = mm::memcg::current();
        let mut b = BACKLOGS.lock();
        match b.get_mut(&lid) {
            Some(e) => e.0 = n,
            None => { b.insert(lid, (n, cg, mm::memcg::Owned::force(cg, mm::memcg::SOCK, 1), Default::default())); return; }
        }
    }
    for sid in sids_of(lid) {
        if let Some(l) = stack_for(sid).as_mut().and_then(|s| s.listens.iter_mut().find(|l| l.lid == lid)) { l.backlog = n; }
    }
    // Room for the SYNs that were dropped until now.
    drivers::netdev::kick();
}

/// The server's side of `listenq`, for a stack of this network namespace and its budget of large sockets.
struct Srv(u16, &'static core::sync::atomic::AtomicUsize);
impl Srv {
    fn of(s: &NetStack, sid: Sid) -> Srv { Srv(s.interface.net_ns(), crate::shard::big_of(sid)) }
}
impl crate::listenq::Host for Srv {
    fn arm(&mut self, set: &mut SocketSet<'static>, l: &Listen) -> Option<SocketHandle> { new_arm(set, l.lid, l.ep, l.fam, None) }
    fn grow(&mut self, set: &mut SocketSet<'static>, lid: u32, h: SocketHandle) {
        let cg = BACKLOGS.lock().get(&lid).map_or(0, |b| b.1);
        grow_tcp_socket(set.get_mut::<tcp::Socket>(h), self.1, For::Cgroup(cg));
    }
    fn next_seq(&mut self) -> u64 { INET_SEQ_GEN.fetch_add(1, Ordering::Relaxed) }
    fn syncookies(&mut self) -> u32 {
        // The place in the sysctl table never changes, and this runs after every poll.
        static AT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);
        let mut k = AT.load(Ordering::Relaxed);
        if k == usize::MAX {
            let Some(at) = sched::ns::netctl_find(b"ipv4/tcp_syncookies") else { return 0 };
            k = at;
            AT.store(k, Ordering::Relaxed);
        }
        sched::ns::netctl_get(self.0, k)
    }
    fn gone(&mut self, l: &Listen, h: SocketHandle, set: &SocketSet<'static>) {
        if !crate::syngate::diag::enabled() { return; }
        let t = set.get::<tcp::Socket>(h);
        let rp = t.remote_endpoint().map_or(0, |e| e.port);
        crate::syngate::diag::out(&alloc::format!("[SYNDIAG] conn gone before accept lid={} port={} rport={} st={:?}\n", l.lid, l.ep.port, rp, t.state()));
    }
}

static NEXT_LID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// A new listener id (never 0).
pub(crate) fn new_lid() -> u32 {
    loop {
        let l = NEXT_LID.fetch_add(1, Ordering::Relaxed);
        if l != 0 { return l; }
    }
}

/// The stacks a listener on `local` lives on.
/// `dev`: of interface number `dev` only (`bounddev`), unless 0.
pub(crate) fn stacks_for(ns: u16, local: IpEndpoint, dev: u32) -> alloc::vec::Vec<Sid> {
    let mut v = stacks_of(ns, local);
    if dev != 0 { v.retain(|&s| bounddev::allows(dev, s)); }
    v
}

fn stacks_of(ns: u16, local: IpEndpoint) -> alloc::vec::Vec<Sid> {
    let mut v = alloc::vec::Vec::new();
    let dynamic = crate::vif::ns_sids_dyn(ns);
    if ns != 0 {
        // Only its own lo (a down lo still holds the listener: it is just
        // unreachable until up).
        // A specific address too: `create` filters by what each stack holds.
        v.extend(dynamic);
        return v;
    }
    if local.addr.is_unspecified() {
        v.push(LO);
        v.extend(iface::nic_sids());
        v.extend(dynamic);
    } else if is_loopback_addr(local.addr) {
        v.push(LO);
    } else {
        v.extend(iface::nic_sids());
        v.extend(dynamic);
    }
    v
}

/// The exact poll key of listener `lid`, the same on every stack it lives
/// on. One helper for the producer (`maintain`, `accept`, `destroy_all`) and
/// the poll answer (`handle_poll`'s `InetListening` arm), so the tag a poller
/// parks with and the key the daemon wakes cannot drift apart. Without it the
/// listener answered no tag, and every poll/epoll set holding one (sshd's
/// tokio reactor) parked broadcast: ~2,800 wakes/s on the laptop.
pub(crate) fn wake_key(lid: u32) -> u64 { sched::poll_key(sched::poll_class::LISTEN, lid) }

/// Every stack of any namespace, for the paths that look a listener up by id.
pub(crate) fn all_sids() -> impl Iterator<Item = Sid> {
    core::iter::once(LO).chain(iface::nic_sids()).chain(crate::vif::all_dyn_sids())
}

/// The family a wildcard listener on `a` is held to: an AF_INET socket's
/// 0.0.0.0 never hears a v6 SYN (it did not matter until ::1 existed); `::`
/// stays dual until IPV6_V6ONLY (L2).
pub(crate) fn wildcard_family(a: IpAddress, v6only: bool) -> Option<IpVersion> {
    match a {
        IpAddress::Ipv4(_) if a.is_unspecified() => Some(IpVersion::Ipv4),
        IpAddress::Ipv6(_) if v6only => Some(IpVersion::Ipv6),
        _ => None,
    }
}

fn listen_ep(local: IpEndpoint) -> IpListenEndpoint {
    IpListenEndpoint { addr: if local.addr.is_unspecified() { None } else { Some(local.addr) }, port: local.port }
}

/// Page cache of this cgroup has to go before its listeners get sockets of the usual size (the low bits), or one at all ([`UNARMED`]).
static SHORT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const UNARMED: u32 = 1 << 16;
/// Does the memory limit of `cg` refuse the smallest socket for a listener?
fn refused(cg: u16) -> bool { mm::memcg::room(cg, sock_pages(TCP_BUF_MIN + TCP_BUF_MIN / 4)).is_err() }

/// Has the daemon something to do in [`make_room`]?
pub(crate) fn short() -> bool { SHORT.load(Ordering::Relaxed) != 0 }
/// The daemon, with no lock held: give back page cache of a cgroup whose listener found no memory within the limit. True: a listener
/// without a socket can have one now, so the stacks need a pass. Its sockets are made under a stack lock, where that cannot be done.
/// Nobody is ended for them: when all is in use, SYNs are dropped until something is freed.
pub(crate) fn make_room() -> bool {
    let v = SHORT.swap(0, Ordering::Relaxed);
    if v == 0 { return false; }
    mm::memcg::make_cache_room_of(v as u16, sock_pages(TCP_RX_BUF + tcp_tx_buf()));
    v & UNARMED != 0 && !refused(v as u16)
}

/// A fresh LISTEN socket for `ep` in `set`, with small buffers (`grow_tcp_socket` has the others). `by`: `Caller` in listen(2), else the listener's cgroup is looked up.
fn new_arm(set: &mut SocketSet<'static>, lid: u32, ep: IpListenEndpoint, fam: Option<IpVersion>, by: Option<For>) -> Option<SocketHandle> {
    if !set.try_reserve_slot() { return None; }
    let cg = BACKLOGS.lock().get(&lid).map_or(0, |b| b.1);
    if by.is_none() && mm::memcg::room(cg, sock_pages(TCP_RX_BUF + tcp_tx_buf())).is_err() {
        let v = cg as u32 | if refused(cg) { UNARMED } else { 0 };
        // One place for all: a listener without any socket is not forgotten for one that only gets small buffers.
        let _ = SHORT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| (v & UNARMED != 0 || old & UNARMED == 0).then_some(v));
    }
    let mut socket = new_tcp_arm(by.unwrap_or(For::Cgroup(cg)))?;
    socket.set_family(fam);
    socket.listen(ep).ok()?;
    Some(set.add(socket))
}

/// Put listener `lid` on stack `sid` and arm it. False when it is not there afterwards (see [`try_create`]).
pub(crate) fn create(sid: Sid, lid: u32, local: IpEndpoint, v6only: bool) -> bool { try_create(sid, lid, local, v6only, None) == Ok(true) }

/// Put listener `lid` on every stack of `ns` that `local` covers. `Ok(n)`: it is on all `n` that exist. Err: one had no
/// memory for it; it is on none then, as a listener that some interface does not reach must not pass for one.
pub(crate) fn create_all(ns: u16, lid: u32, local: IpEndpoint, v6only: bool, dev: u32) -> Result<usize, ()> {
    let mut n = 0;
    for sid in stacks_for(ns, local, dev) {
        match try_create(sid, lid, local, v6only, Some(For::Caller)) { Ok(there) => n += there as usize, Err(()) => { destroy_all(lid); return Err(()); } }
    }
    Ok(n)
}

/// The option value `dev` of a listener changed: it goes on the stacks that covers and off all others. ENOMEM: as before.
///
/// The new sockets count for the listener's cgroup, as all of its. When that is the caller's, its limit is an answer (`handle`
/// makes room and calls again); when another process set the option, a socket without room is made later, as for a new stack.
///
/// The caller holds SOCK_TABLES and has seen there that the listener is a socket's: whoever ends it changes the table first and
/// calls `destroy_all` then, which finds what is made here.
pub(crate) fn rebind(ns: u16, lid: u32, local: IpEndpoint, v6only: bool, dev: u32) -> Result<(), i32> {
    let has = |sid: Sid| stack_for(sid).as_ref().is_some_and(|s| s.listens.iter().any(|l| l.lid == lid));
    let own = BACKLOGS.lock().get(&lid).is_some_and(|b| b.1 == mm::memcg::current());
    let mut new = alloc::vec::Vec::new();
    for sid in stacks_for(ns, local, dev).into_iter().filter(|&s| !has(s)) {
        if new.try_reserve(1).is_err() || try_create(sid, lid, local, v6only, own.then_some(For::Caller)).is_err() {
            for s in new { destroy(s, lid); } // and what they counted is given back
            return Err(-12);
        }
        new.push(sid);
    }
    REGISTRY.lock().update(lid, (local, v6only, dev)); // for the stacks to come
    for sid in sids_of(lid).filter(|&s| !bounddev::allows(dev, s)) { destroy(sid, lid); }
    sched::wake_poll_key(wake_key(lid));
    Ok(())
}

/// `Ok(false)`: no such stack; `Err`: no memory. Takes that stack's lock.
fn try_create(sid: Sid, lid: u32, local: IpEndpoint, v6only: bool, by: Option<For>) -> Result<bool, ()> {
    let mut stack = stack_for(sid);
    let Some(s) = stack.as_mut() else { return Ok(false) };
    // Idempotent: listen() and a late stack's `adopt` may both get here.
    if s.listens.iter().any(|l| l.lid == lid) { return Ok(true); }
    let ep = listen_ep(local);
    let fam = wildcard_family(local.addr, v6only);
    // Room for the entry first: an armed socket without one would take SYNs for nobody.
    if mm::failinj::fail(mm::failinj::NET_LISTEN) || s.listens.try_reserve(1).is_err() || !s.interface.add_listening(ep, fam) { return Err(()); }
    let (backlog, total) = BACKLOGS.lock().get(&lid).map(|b| (b.0, b.3.clone())).unwrap_or((crate::listenq::ACCEPT_MAX, Default::default()));
    // A failed arm (no memory) leaves the entry without one, as a full queue does: `maintain_one` arms it later.
    let arm = new_arm(&mut s.socket_set, lid, ep, fam, by);
    // listen(2) at the memory limit of the cgroup: ENOMEM, and `handle` makes room for another try.
    if by.is_some() && arm.is_none() && refused(mm::memcg::current()) { s.interface.remove_listening(ep, fam); return Err(()); }
    s.listens.push(Listen { lid, ep, fam, backlog, share: crate::listenq::Share::new(total), arm, queue: alloc::vec::Vec::new(), seq: 0,
        cookies: sid as usize != LO as usize && (sid as usize) < iface::SHARD_BASE && s.loopback_dev.is_none(), cookies_until: 0 });
    if let Some(b) = shard_bit(sid) { *SHARD_MASK.lock().entry(lid).or_insert(0) |= b; }
    Ok(true)
}

/// Shard copies of each listener: bit k = a copy on shard k. A leaf lock, taken under a stack lock.
static SHARD_MASK: Mutex<alloc::collections::BTreeMap<u32, u16>> = Mutex::new(alloc::collections::BTreeMap::new());

fn shard_bit(sid: Sid) -> Option<u16> { (sid as usize).checked_sub(iface::SHARD_BASE).map(|k| 1u16 << k) }

/// The stacks listener `lid` may hold connections on: `all_sids` plus its shard copies.
pub(crate) fn sids_of(lid: u32) -> impl Iterator<Item = Sid> { all_sids().chain(shard_sids_of(lid)) }

/// When the oldest completed connection waiting on stack `sid` for `lid` left LISTEN. Takes that stack's lock.
pub(crate) fn oldest_ready(sid: Sid, lid: u32) -> Option<u64> {
    let stack = stack_for(sid);
    let s = stack.as_ref()?;
    let l = s.listens.iter().find(|l| l.lid == lid)?;
    l.queue.iter().find(|p| ready_state(s.socket_set.get::<tcp::Socket>(p.h).state())).map(|p| p.since)
}

/// The shards holding a copy of listener `lid`.
pub(crate) fn shard_sids_of(lid: u32) -> impl Iterator<Item = Sid> {
    let m = if crate::shard::any_built() { SHARD_MASK.lock().get(&lid).copied().unwrap_or(0) } else { 0 };
    (0..16usize).filter(move |k| m >> k & 1 != 0).map(crate::shard::sid_of)
}

/// The registered listeners a netns-0 loopback connect to `remote` would reach, as (lid, endpoint, v6only).
pub(crate) fn covering(remote: IpEndpoint) -> alloc::vec::Vec<(u32, IpEndpoint, bool)> {
    let fam = match remote.addr { IpAddress::Ipv4(_) => IpVersion::Ipv4, _ => IpVersion::Ipv6 };
    REGISTRY.lock().snapshot().into_iter().filter_map(|(lid, (local, v6only, dev))| {
        let ok = bounddev::allows(dev, LO) && local.port == remote.port
            && (local.addr.is_unspecified() || local.addr == remote.addr)
            && wildcard_family(local.addr, v6only).map_or(true, |f| f == fam);
        ok.then_some((lid, local, v6only))
    }).collect()
}

/// After a shard copy was made: take it off again when the listener is no longer registered.
/// True when it was gone and the copy was removed.
pub(crate) fn recheck(sid: Sid, lid: u32) -> bool {
    if REGISTRY.lock().contains(lid) { return false; }
    destroy(sid, lid);
    true
}

/// Every live listener, for stacks built after it (`latestack`).
static REGISTRY: Mutex<crate::latestack::Registry<(IpEndpoint, bool, u32)>> = Mutex::new(crate::latestack::Registry::new());

/// Record listener `lid` before it is put on the existing stacks.
pub(crate) fn register(lid: u32, local: IpEndpoint, v6only: bool, dev: u32) { REGISTRY.lock().register(lid, (local, v6only, dev)); }

/// The NIC with interface number `dev` is gone: listeners bound to it wait for no later one with that number.
pub(crate) fn nic_gone(dev: u32) { REGISTRY.lock().each(|e| if e.2 == dev { e.2 |= bounddev::GONE; }); }

/// Stack `sid` was just built: put every registered listener that belongs
/// on it there. Returns how many it carries. Caller holds no net lock.
pub(crate) fn adopt(sid: Sid) -> usize {
    let snap = REGISTRY.lock().snapshot();
    let mut missed = (0usize, 0u16);
    let n = crate::latestack::adopt(&snap, |(local, _, dev)| stacks_for(0, *local, *dev).contains(&sid),
        |lid, (local, v6only, _)| match try_create(sid, lid, *local, *v6only, None) {
            Ok(there) => there,
            Err(()) => { missed = (missed.0 + 1, local.port); false }
        },
        |lid| REGISTRY.lock().contains(lid),
        |lid| destroy(sid, lid));
    if missed.0 != 0 { iface::missed_sockets(sid, b"listener", missed); }
    n
}

/// Take listener `lid` off every stack and wake its pollers: whoever is
/// parked on it (another thread of the closing process, or a disconnect by
/// connect(AF_UNSPEC)) re-probes and sees the socket's new state. Takes one
/// stack lock at a time; none is held across the wake.
pub(crate) fn destroy_all(lid: u32) {
    REGISTRY.lock().unregister(lid);
    for sid in all_sids().chain(crate::shard::built_sids()) { destroy(sid, lid); }
    SHARD_MASK.lock().remove(&lid);
    BACKLOGS.lock().remove(&lid);
    sched::wake_poll_key(wake_key(lid));
}

/// Take listener `lid` off stack `sid`: its LISTEN socket goes, connections
/// nobody accepted are reset (as Linux does when a listener closes). Takes
/// that stack's lock.
fn destroy(sid: Sid, lid: u32) {
    let mut stack = stack_for(sid);
    let Some(s) = stack.as_mut() else { return };
    let Some(i) = s.listens.iter().position(|l| l.lid == lid) else { return };
    let l = s.listens.swap_remove(i);
    s.interface.remove_listening(l.ep, l.fam);
    if let Some(b) = shard_bit(sid) {
        let mut m = SHARD_MASK.lock();
        if let Some(v) = m.get_mut(&lid) { *v &= !b; if *v == 0 { m.remove(&lid); } }
    }
    if let Some(a) = l.arm { s.remove_socket(a); }
    for crate::listenq::Pending { h, .. } in l.queue {
        s.reset_socket(h);
    }
}

/// Every listener of a stack, after its poll. Caller holds the stack lock.
/// Each listener whose edge-seq moved goes into `keys` (the daemon wakes
/// them once every stack lock is released), and the returned mask holds
/// their bloom bits, for when `keys` overflows into a bit wake.
pub(crate) fn maintain(s: &mut NetStack, sid: Sid, now: u64, keys: &mut sched::WakeKeys) -> u64 {
    if s.listens.is_empty() { return 0; }
    let mut srv = Srv::of(s, sid);
    let NetStack { socket_set, listens, pinned_dead, .. } = s;
    let mut mask = 0u64;
    for l in listens.iter_mut() {
        if maintain_one(socket_set, pinned_dead, l, now, &mut srv) {
            keys.push(wake_key(l.lid));
            mask |= sched::poll_key_bit(wake_key(l.lid));
        }
    }
    mask
}

/// Before a poll: bring the listeners up to date if accept() or a connection on another stack opened or filled the queue of
/// one of them, which the SYNs of this poll have to find. As [`maintain`].
pub(crate) fn refresh(s: &mut NetStack, sid: Sid, now: u64, keys: &mut sched::WakeKeys) -> u64 {
    if s.listens.iter().any(|l| l.stale()) { maintain(s, sid, now, keys) } else { 0 }
}

/// The oldest completed connection of listener `lid` on stack `sid`, taken
/// out of its queue (the caller owns the handle from now on). Takes that
/// stack's lock.
pub(crate) fn accept(sid: Sid, lid: u32) -> Option<crate::listenq::Pending> {
    let mut moved = false;
    let r = (|| {
        let mut stack = stack_for(sid);
        let s = stack.as_mut()?;
        let mut srv = Srv::of(s, sid);
        let NetStack { socket_set, listens, pinned_dead, .. } = s;
        let l = listens.iter_mut().find(|l| l.lid == lid)?;
        moved |= maintain_one(socket_set, pinned_dead, l, sched::monotonic_ns(), &mut srv);
        let i = l.queue.iter().position(|p| ready_state(socket_set.get::<tcp::Socket>(p.h).state()))?;
        let h = l.queue.remove(i);
        // A slot freed in the queue: re-arm if it was full.
        moved |= maintain_one(socket_set, pinned_dead, l, sched::monotonic_ns(), &mut srv);
        Some(h)
    })();
    // The daemon's own `maintain` runs after every poll, so this never
    // fires today; it keeps the contract of `maintain_one` (an edge is
    // always woken) should a state ever change elsewhere.
    if moved { sched::wake_poll_key(wake_key(lid)); }
    r
}

/// `p`, that [`accept`] took on stack `sid`, waits again for the next accept, at its old place. Err: the listener is gone or
/// there is no memory; the connection is the caller's to end.
pub(crate) fn give_back(sid: Sid, lid: u32, p: crate::listenq::Pending) -> Result<(), SocketHandle> {
    let mut stack = stack_for(sid);
    let Some(s) = stack.as_mut() else { return Err(p.h) };
    let mut srv = Srv::of(s, sid);
    let NetStack { socket_set, listens, pinned_dead, .. } = s;
    let Some(l) = listens.iter_mut().find(|l| l.lid == lid) else { return Err(p.h) };
    crate::listenq::put_back(l, p)?;
    maintain_one(socket_set, pinned_dead, l, sched::monotonic_ns(), &mut srv);
    drop(stack);
    // Another acceptor may have found the queue empty meanwhile.
    sched::wake_poll_key(wake_key(lid));
    Ok(())
}

/// Whether a completed connection is waiting on stack `sid`, and the
/// listener's edge-seq there. Takes that stack's lock.
pub(crate) fn ready_seq(sid: Sid, lid: u32) -> (bool, u64) {
    let mut stack = stack_for(sid);
    let Some(s) = stack.as_mut() else { return (false, 0) };
    let Some(l) = s.listens.iter().find(|l| l.lid == lid) else { return (false, 0) };
    let set = &s.socket_set;
    let ready = l.queue.iter().any(|p| ready_state(set.get::<tcp::Socket>(p.h).state()))
        || l.arm.map_or(false, |a| ready_state(set.get::<tcp::Socket>(a).state()));
    (ready, l.seq)
}

/// (handshakes in progress, connections waiting for accept) of listener
/// `lid` across every stack, for /proc and the socket dump.
pub(crate) fn backlog(lid: u32) -> (usize, usize) {
    let (mut syn, mut est) = (0, 0);
    for sid in sids_of(lid) {
        let stack = stack_for(sid);
        let Some(s) = stack.as_ref() else { continue };
        let Some(l) = s.listens.iter().find(|l| l.lid == lid) else { continue };
        for p in l.queue.iter() {
            match s.socket_set.get::<tcp::Socket>(p.h).state() {
                tcp::State::SynReceived => syn += 1,
                st if ready_state(st) => est += 1,
                _ => {}
            }
        }
    }
    (syn, est)
}

/// `/proc/net/listen`: every listener on every stack, then each registered
/// listener with how many of the stacks it belongs on carry it. A line
/// `missing` names a stack that should hold a listener and does not (the
/// symptom lane pisshrace fixed: SYNs on that interface get an RST).
pub(crate) fn proc_listen(w: &mut dyn core::fmt::Write, ns: u16) {
    let name = |sid: Sid| -> alloc::string::String {
        if sid == LO { return "lo".into(); }
        if sid as usize >= iface::SHARD_BASE { return alloc::format!("lo#{}", sid as usize - iface::SHARD_BASE); }
        drivers::netdev::iter().find(|n| iface::sid_of(n.id) == sid)
            .map(|n| alloc::string::String::from(n.name())).unwrap_or_else(|| alloc::format!("sid{}", sid))
    };
    let mut have: alloc::vec::Vec<(Sid, u32)> = alloc::vec::Vec::new();
    for sid in crate::procnet::sids(ns) {
        let nm = name(sid);
        let mut stack = stack_for(sid);
        let Some(s) = stack.as_mut() else { let _ = writeln!(w, "{} nostack", nm); continue };
        for l in s.listens.iter() {
            have.push((sid, l.lid));
            let arm = match l.arm {
                Some(h) => alloc::format!("{:?}", s.socket_set.get::<tcp::Socket>(h).state()),
                None => "none".into(),
            };
            let _ = writeln!(w, "{} lid {} port {} arm {} queue {}", nm, l.lid, l.ep.port, arm, l.queue.len());
        }
    }
    // (Only those of namespace 0 are registered.)
    if ns != 0 { return; }
    for (lid, (local, _, dev)) in REGISTRY.lock().snapshot() {
        let want = stacks_for(0, local, dev);
        let on = want.iter().filter(|sid| have.contains(&(**sid, lid))).count();
        let _ = write!(w, "registered lid {} {} on {}/{}", lid, local, on, want.len());
        for sid in want.iter().filter(|sid| !have.contains(&(**sid, lid))) { let _ = write!(w, " missing {}", name(*sid)); }
        let _ = writeln!(w);
    }
}
