//! UDP servers bound to INADDR_ANY: one smoltcp socket on every stack.
//!
//! A UDP socket lives on one stack (see `udp_materialize`), which for a
//! socket bound to 0.0.0.0:PORT was the default route's: it received only
//! what arrived on that interface (never on loopback, never on a second NIC
//! or wifi0), and on a machine whose default route moves (roaming, the cable
//! pulled) it stayed deaf on the interface that now carries the traffic.
//!
//! A socket bound to INADDR_ANY with an explicit port (a server: Linux's
//! wildcard bind) therefore gets a *mirror* on every other stack, bound to
//! the same port. The table entry keeps naming one socket (the primary,
//! where it was created); this table, keyed by the socket's open file
//! description, names the rest. Receive and poll look at all of them; a send
//! leaves from the stack the destination routes through (so the source
//! address is that interface's, as Linux picks it), falling back to the
//! primary. Sockets bound to port 0, connected sockets and sockets bound to
//! an address keep one stack (clients: replies come back where they left), and
//! a wildcard server that connect()s collapses to the socket on its peer's
//! stack (`collapse`).
//!
//! Lock order: SOCK_TABLES, then this leaf map, then one stack at a time —
//! the map is never held while a stack is locked.

use super::*;

/// Datagrams a mirror's receive buffer has slots for.
const MIRROR_RX_SLOTS: usize = 256;

/// Mirrors: smaller receive buffers than a primary's, but room for the
/// largest datagram both ways (a send leaves through the mirror on the
/// destination's interface; with 32 KiB a 64 KiB datagram never fit).
///
/// They count for `cg`, the cgroup of the server. At its limit there is no mirror; the server does without one, so nobody has to end for it.
fn new_mirror_socket(cg: u16) -> Option<udp::Socket<'static>> {
    let lists = udp_lists(MIRROR_RX_SLOTS, 32);
    let rxb = alloc_net_buf(128 * 1024, 16 * 1024, 8 * 1024 + lists, For::Cgroup(cg))?;
    let txb = alloc_net_buf(128 * 1024, 8 * 1024, rxb.len() + lists, For::Cgroup(cg))?;
    // About what Linux's default receive buffer holds of small datagrams (212992 bytes, 768 each):
    // with 64 slots a sender on another CPU overran the reader before it was awake.
    let mut slots = alloc::vec::Vec::new();
    slots.try_reserve_exact(MIRROR_RX_SLOTS).ok()?;
    slots.resize(MIRROR_RX_SLOTS, udp::PacketMetadata::EMPTY);
    let mut rx = udp::PacketBuffer::new(slots, rxb);
    let mut tx = udp::PacketBuffer::new(alloc::vec![udp::PacketMetadata::EMPTY; 32], txb);
    rx.count_for(cg, sock_count);
    tx.count_for(cg, sock_count);
    Some(udp::Socket::new(rx, tx))
}

/// Number of wildcard servers: `of` answers None without the map lock while it is 0.
static MIRRORS_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// One wildcard server: the socket on each stack, primary included.
#[derive(Clone, Copy)]
struct Mirrors {
    hs: [Option<SocketHandle>; MIRROR_STACKS],
    /// Bit `sid`: `hs[sid]` is set (kept by `set`); a lookup reads only those.
    mask: u64,
    /// The stack the last datagram came from: the next receive looks there first.
    first: Sid,
}

const _: () = assert!(MIRROR_STACKS <= u64::BITS as usize);

impl Mirrors {
    fn new(first: Sid) -> Self { Mirrors { hs: [None; MIRROR_STACKS], mask: 0, first } }
    fn set(&mut self, sid: Sid, h: Option<SocketHandle>) {
        self.hs[sid as usize] = h;
        if h.is_some() { self.mask |= 1 << sid; } else { self.mask &= !(1 << sid); }
    }
    /// Every (stack, socket), `lead` first, then round from there (`rxturn::after`).
    fn list(&self, lead: (Sid, SocketHandle)) -> Socks {
        let mut v = Socks::one(lead);
        for sid in crate::rxturn::after(self.mask, lead.0 as u32) {
            if let Some(h) = self.hs[sid as usize] { v.push((sid as Sid, h)); }
        }
        v
    }
}

/// The sockets of a server, one per stack. The usual handful (lo, a NIC or two, a bridge) needs no
/// heap: a receive and a poll build one of these for every datagram.
pub(crate) struct Socks { v: [(Sid, SocketHandle); SOCKS_INLINE], n: usize, more: alloc::vec::Vec<(Sid, SocketHandle)>, short: bool }
const SOCKS_INLINE: usize = 6;

impl Socks {
    pub(crate) fn one(x: (Sid, SocketHandle)) -> Self { Socks { v: [x; SOCKS_INLINE], n: 1, more: alloc::vec::Vec::new(), short: false } }
    /// Some sockets are missing: there was no memory for the long list.
    pub(crate) fn short(&self) -> bool { self.short }
    fn push(&mut self, x: (Sid, SocketHandle)) {
        if self.n < SOCKS_INLINE { self.v[self.n] = x; self.n += 1; return; }
        if self.more.try_reserve(self.n + 1).is_err() { self.short = true; return; }
        if self.more.is_empty() { self.more.extend_from_slice(&self.v); }
        self.more.push(x);
    }
}
impl core::ops::Deref for Socks {
    type Target = [(Sid, SocketHandle)];
    fn deref(&self) -> &Self::Target { if self.more.is_empty() { &self.v[..self.n] } else { &self.more } }
}

fn mirrors_remove(ofd: u32) -> Option<Mirrors> {
    let mut m = MIRRORS.lock();
    let r = m.remove(&ofd);
    MIRRORS_N.store(m.len(), core::sync::atomic::Ordering::Release);
    r
}

static MIRRORS: Mutex<alloc::collections::BTreeMap<u32, Mirrors>> =
    Mutex::new(alloc::collections::BTreeMap::new());

/// Port of each wildcard server in MIRRORS, for a stack built after it
/// (`adopt`). Leaf lock, taken after MIRRORS when both are needed.
/// (port, family): an AF_INET server's mirrors never hear v6 datagrams, nor a V6ONLY
/// AF_INET6 server's v4 ones.
/// Last: the cgroup its sockets count for. The first of them holds the number.
static PORTS: Mutex<crate::latestack::Registry<(u16, Option<smoltcp::wire::IpVersion>, u16, u16)>> = Mutex::new(crate::latestack::Registry::new());

/// Stack `sid` was removed: its mirror sockets went with it.
pub(crate) fn forget_sid(sid: Sid) {
    for m in MIRRORS.lock().values_mut() { m.set(sid, None); }
}

/// Stack `sid` was just built (wifi0, once its MAC is known; a tun link), or a namespace's `lo` came up:
/// give every wildcard server without a socket there one. A server that had none left (or none yet) goes
/// on with it. Returns how many servers got one. Caller holds no net lock.
pub(crate) fn adopt(sid: Sid) -> usize {
    let snap = PORTS.lock().snapshot();
    // The commit below checks, under MIRRORS, that the server still is one;
    // from then on `release`/`collapse` own the mirror like any other.
    let mut missed = (0usize, 0u16);
    let n = crate::latestack::adopt(&snap, |e| iface::ns_sids(e.2).contains(&sid),
        |ofd, pf| match put_on(sid, ofd, *pf) {
            Ok(Some(h)) => { bind_pending(ofd, sid, h); true }
            Ok(None) => false,
            Err(()) => { missed = (missed.0 + 1, pf.0); false }
        },
        |_| true, |_| {});
    if missed.0 != 0 { iface::missed_sockets(sid, b"udp server", missed); }
    // Whoever waits at one of them waits on the keys of the sockets it had: it looks at the new one too.
    if n != 0 { sock_state_moved(&[KEY_ALL]); }
    n
}

/// Server `ofd` has no primary (`InetBound`): its new socket `h` on `sid` becomes it.
fn bind_pending(ofd: u32, sid: Sid, h: SocketHandle) {
    let mut tbls = SOCK_TABLES.lock();
    // Closed, connected or bound to an interface meanwhile: `h` is no longer the server's.
    if of(ofd).and_then(|hs| hs[sid as usize]) != Some(h) { return; }
    let take = |st: &mut SockState| if matches!(st, SockState::InetBound { .. }) {
        *st = SockState::InetConnected { socket_handle: h, remote_endpoint: None, sid };
    };
    for t in tbls.iter_mut().filter(|t| t.in_use) {
        for e in t.socks.iter_mut().filter(|e| e.in_use && e.ofd == ofd) { take(&mut e.state); }
    }
    if let Some(sh) = tbls.inet.get_mut(&ofd) { take(&mut sh.state); }
}

/// Give server `ofd` a socket on stack `sid`. `Ok(None)`: it has one, is no server any more, or there is no such stack. Err: no memory.
fn put_on(sid: Sid, ofd: u32, (port, fam, _, cg): (u16, Option<smoltcp::wire::IpVersion>, u16, u16)) -> Result<Option<SocketHandle>, ()> {
    // `of` also drops the socket of an earlier stack `sid`, which would keep the new one out.
    if of(ofd).is_none_or(|hs| hs[sid as usize].is_some()) { return Ok(None); }
    let h = {
        let mut stack = stack_for(sid);
        let Some(s) = stack.as_mut() else { return Ok(None) };
        let mut socket = new_mirror_socket(cg).ok_or(())?;
        if socket.bind(port).is_err() { return Ok(None); }
        if fam.is_some() { socket.set_family(fam); }
        socket.set_reuseport(sock_opts(ofd).reuseport);
        socket.set_owner(ofd);
        socket.set_rx_limit(udp_rx_limit(ofd));
        if !s.socket_set.try_reserve_slot() { return Err(()); }
        s.socket_set.add(socket)
    };
    // Commit only into a server that is still a wildcard one and
    // has no socket there yet; otherwise the new one goes again.
    let kept = match MIRRORS.lock().get_mut(&ofd) {
        Some(m) if m.hs[sid as usize].is_none() => { m.set(sid, Some(h)); true }
        _ => false,
    };
    if !kept {
        let mut stack = stack_for(sid);
        if let Some(s) = stack.as_mut() { release_inet_socket(s, h); }
    }
    Ok(kept.then_some(h))
}

/// Before server `ofd` is left with its socket on `sid` alone (`bounddev`): it has one there. False: no memory.
pub(crate) fn ensure(ofd: u32, sid: Sid) -> bool {
    if of(ofd).is_some_and(|hs| hs[sid as usize].is_some()) { return true; }
    let e = PORTS.lock().find(ofd);
    let Some(e) = e else { return false };
    if put_on(sid, ofd, e).is_ok() { return of(ofd).is_some_and(|hs| hs[sid as usize].is_some()); }
    // At the limit of the caller's own cgroup: `handle` makes room and calls again.
    if e.3 == mm::memcg::current() {
        let least = sock_pages(24 * 1024);
        if let Err(node) = mm::memcg::room(e.3, least) { mm::memcg::refuse(node, least); }
    }
    false
}

/// The per-stack sockets of description `ofd` (`None` = not a wildcard
/// server: one stack only).
pub(crate) fn of(ofd: u32) -> Option<[Option<SocketHandle>; MIRROR_STACKS]> { with(ofd, |m| m.hs) }

/// The primary of `ofd` went with its stack: the socket that takes its place, one that is still there.
/// None when it has none, or is no server. A server without sockets stays one: its next interface takes it
/// over (`adopt`), and so does its next send (`udp_materialize`). Caller holds SOCK_TABLES.
pub(crate) fn heir(ofd: u32) -> Option<(Sid, SocketHandle)> {
    of(ofd)?.iter().enumerate().find_map(|(sid, h)| h.map(|h| (sid as Sid, h)).filter(|x| is_live(x.0, x.1)))
}

/// The family server `ofd` is held to (`Some(None)`: both). None: not a wildcard server.
pub(crate) fn family(ofd: u32) -> Option<Option<smoltcp::wire::IpVersion>> {
    if !is_server(ofd) { return None; }
    PORTS.lock().find(ofd).map(|e| e.1)
}

/// Whether description `ofd` is a wildcard server.
pub(crate) fn is_server(ofd: u32) -> bool {
    ofd != 0 && MIRRORS_N.load(core::sync::atomic::Ordering::Acquire) != 0 && MIRRORS.lock().contains_key(&ofd)
}

/// Every (stack, socket) of server `ofd`, `primary` first (`None` = not a wildcard server).
pub(crate) fn socks(ofd: u32, primary: (Sid, SocketHandle)) -> Option<Socks> { listed(ofd, |_| Some(primary)) }

/// As `socks`, in the order a receive looks at them: the stack that had the last datagram first,
/// so a server busy on one interface does not lock the others' stacks for each datagram.
pub(crate) fn rx_socks(ofd: u32) -> Option<Socks> {
    listed(ofd, |m| {
        let sid = if m.hs[m.first as usize].is_some() { m.first } else { m.mask.trailing_zeros() as Sid };
        m.hs.get(sid as usize).copied().flatten().map(|h| (sid, h))
    })
}

/// The list of server `ofd` led by the socket `lead` picks. One too long for `Socks`' inline part
/// is built from a copy, so that nothing is allocated under the map lock.
fn listed(ofd: u32, lead: impl FnOnce(&Mirrors) -> Option<(Sid, SocketHandle)>) -> Option<Socks> {
    let r = with(ofd, |m| {
        let lead = lead(m)?;
        // The lead may be missing in the mask (its stack was removed): one more than the bits.
        Some(if (m.mask.count_ones() as usize) < SOCKS_INLINE { Ok(m.list(lead)) } else { Err((*m, lead)) })
    }).flatten()?;
    Some(r.unwrap_or_else(|(m, lead)| m.list(lead)))
}

/// A receive took a datagram from stack `sid`, having looked at `order` (`rx_socks`). After
/// `rxturn::TURN` datagrams from one stack the next one has its turn, so none waits for ever.
pub(crate) fn rx_took(ofd: u32, order: &Socks, sid: Sid) {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
    if order.len() < 2 { return; }
    // Datagrams since the last turn. Two servers may share a counter: a turn then comes early.
    static TAKEN: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
    let count = || TAKEN[ofd as usize % TAKEN.len()].fetch_add(1, Relaxed);
    let Some(next) = crate::rxturn::next(order[0].0, order[1].0, sid, count) else { return };
    if let Some(m) = MIRRORS.lock().get_mut(&ofd) { m.first = next; }
}

/// Run `f` on the entry of server `ofd` under the map lock (no stack may be locked in it).
fn with<R>(ofd: u32, f: impl FnOnce(&Mirrors) -> R) -> Option<R> {
    if ofd == 0 || MIRRORS_N.load(core::sync::atomic::Ordering::Acquire) == 0 { return None; }
    // A mirror on a stack that was freed (DELLINK / netns reap) names a socket
    // that is gone, or worse a socket of a new stack at the same id: callers
    // `get_mut` these handles, which panics on a stale one. Stacks come and go
    // rarely (`STACK_GEN` counts it), so one sweep per change drops the dead
    // mirrors from the map instead of every call locking every mirror's stack.
    let g = crate::STACK_GEN.load(core::sync::atomic::Ordering::Acquire);
    if SWEPT_GEN.load(core::sync::atomic::Ordering::Acquire) != g { sweep(g); }
    MIRRORS.lock().get(&ofd).map(f)
}

/// Generation of `STACK_GEN` the map was last swept for.
static SWEPT_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);

/// Clear every mirror whose stack or socket is gone. Map lock released while the stacks are locked.
fn sweep(g: u64) {
    let snap: alloc::vec::Vec<(u32, [Option<SocketHandle>; MIRROR_STACKS])> =
        MIRRORS.lock().iter().map(|(k, v)| (*k, v.hs)).collect();
    let mut dead = alloc::vec::Vec::new();
    for (ofd, hs) in snap.iter() {
        for (sid, h) in hs.iter().enumerate() {
            let Some(x) = *h else { continue };
            let live = stack_for(sid as Sid).as_ref().map_or(false, |s| s.socket_set.contains(x));
            if !live { dead.push((*ofd, sid, x)); }
        }
    }
    if !dead.is_empty() {
        let mut m = MIRRORS.lock();
        for (ofd, sid, x) in dead {
            if let Some(e) = m.get_mut(&ofd) { if e.hs[sid] == Some(x) { e.set(sid as Sid, None); } }
        }
    }
    SWEPT_GEN.store(g, core::sync::atomic::Ordering::Release);
}

/// Give a just-materialized wildcard server socket (`primary` on `psid`,
/// port `port`) a socket on every other stack. Caller holds SOCK_TABLES.
pub(crate) fn create(ns: u16, ofd: u32, psid: Sid, primary: SocketHandle, port: u16, fam: Option<smoltcp::wire::IpVersion>) {
    if ofd == 0 { return; }
    let mut hs = Mirrors::new(psid);
    hs.set(psid, Some(primary));
    // The primary's: whoever takes a server off its interface (`bounddev`) may be in another one.
    let cg = stack_for(psid).as_ref().and_then(|s| s.socket_set.try_get::<udp::Socket>(primary)).map_or(0, |u| u.counted_for());
    for sid in iface::ns_sids(ns) {
        if sid == psid { continue; }
        let mut stack = stack_for(sid);
        let Some(s) = stack.as_mut() else { continue };
        let Some(mut socket) = new_mirror_socket(cg) else { continue };
        if socket.bind(port).is_err() { continue; }
        if fam.is_some() { socket.set_family(fam); }
        // SO_REUSEPORT: the group's unicast spreading (smoltcp's demux).
        socket.set_reuseport(sock_opts(ofd).reuseport);
        socket.set_owner(ofd);
        socket.set_rx_limit(udp_rx_limit(ofd));
        if !s.socket_set.try_reserve_slot() { continue; }
        hs.set(sid, Some(s.socket_set.add(socket)));
    }
    { let mut m = MIRRORS.lock(); m.insert(ofd, hs); MIRRORS_N.store(m.len(), core::sync::atomic::Ordering::Release); }
    // A stack built later in the namespace (wifi0, a veth) takes the server over (`adopt`).
    PORTS.lock().register(ofd, (port, fam, ns, cg));
}

/// A wildcard bind in a namespace without an interface that is up: no sockets yet, but registered, so the
/// first one there (`adopt`) becomes its primary. Caller holds SOCK_TABLES.
pub(crate) fn create_pending(ns: u16, ofd: u32, port: u16, fam: Option<smoltcp::wire::IpVersion>) {
    if ofd == 0 { return; }
    { let mut m = MIRRORS.lock(); m.insert(ofd, Mirrors::new(LO)); MIRRORS_N.store(m.len(), core::sync::atomic::Ordering::Release); }
    PORTS.lock().register(ofd, (port, fam, ns, mm::memcg::current()));
}

/// The socket is gone (its last holder let go), or gets a new set: remove the mirrors (`primary`
/// is released by the caller). No stack locked. The primary may have gone with its stack and a mirror
/// be on a new one of the same number: only the very socket is left out.
pub(crate) fn release(ofd: u32, primary: Option<(Sid, SocketHandle)>) {
    if ofd == 0 { return; }
    PORTS.lock().unregister(ofd);
    let Some(m) = mirrors_remove(ofd) else { return };
    for (sid, h) in m.hs.iter().enumerate() {
        let Some(h) = *h else { continue };
        if Some((sid as Sid, h)) == primary { continue; }
        if let Some(s) = live(&mut stack_for(sid as Sid), h) { release_inet_socket(s, h); }
    }
}

/// A wildcard server that connect()s: from then on it talks to one peer,
/// which reaches it through stack `keep` (the route's), so every socket but
/// the one on `keep` goes and the description stops being a wildcard
/// server. `None`: it was not one. `Some(h)`: its socket on `keep`, `None`
/// when it had none there (then all of them are gone). What the others have
/// queued goes to the one that stays, as far as it has room. Caller holds
/// SOCK_TABLES; the map is released before any stack is locked.
pub(crate) fn collapse(ofd: u32, keep: Sid) -> Option<Option<SocketHandle>> {
    if !is_server(ofd) { return None; }
    let hs = mirrors_remove(ofd)?.hs;
    PORTS.lock().unregister(ofd);
    let kept = hs[keep as usize];
    for (sid, h) in hs.iter().enumerate() {
        let Some(h) = *h else { continue };
        if sid as Sid == keep { continue; }
        let queued = stack_for(sid as Sid).as_mut().and_then(|s| { let q = take_queued(s, h); release_inet_socket(s, h); q });
        if let (Some(q), Some(k)) = (queued, kept) { append_queued(keep, k, q); }
    }
    Some(kept)
}

/// The datagrams waiting at UDP socket `h`, which is about to go, None when there are none.
pub(crate) fn take_queued(s: &mut NetStack, h: SocketHandle) -> Option<udp::PacketBuffer<'static>> {
    s.socket_set.try_get_mut::<udp::Socket>(h).filter(|u| u.can_recv()).map(|u| u.take_rx())
}
/// Hand them to `h` on stack `sid`. Takes that stack's lock; the old buffer goes after it.
pub(crate) fn append_queued(sid: Sid, h: SocketHandle, mut q: udp::PacketBuffer<'static>) {
    if let Some(u) = stack_for(sid).as_mut().and_then(|s| s.socket_set.try_get_mut::<udp::Socket>(h)) { u.append_rx(&mut q); }
}

/// The stack and socket a datagram to `dest` leaves from.
pub(crate) fn send_via(ns: u16, hs: &[Option<SocketHandle>; MIRROR_STACKS], primary: (Sid, SocketHandle), dest: IpAddress)
    -> (Sid, SocketHandle)
{
    match iface::route_select(ns, dest) {
        Some(sid) => match hs[sid as usize] {
            Some(h) => (sid, h),
            None => primary,
        },
        None => primary,
    }
}

/// Every (stack, socket) of a set of mirrors (`icmpany` too), primary first.
pub(crate) fn order(hs: &[Option<SocketHandle>; MIRROR_STACKS], primary: (Sid, SocketHandle))
    -> impl Iterator<Item = (Sid, SocketHandle)> + '_
{
    core::iter::once(primary).chain(hs.iter().enumerate()
        .filter_map(move |(sid, h)| h.filter(|_| sid as Sid != primary.0).map(|h| (sid as Sid, h))))
}

/// The `hs` of a socket with no mirrors.
pub(crate) const NO_MIRRORS: [Option<SocketHandle>; MIRROR_STACKS] = [None; MIRROR_STACKS];
