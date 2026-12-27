//! Raw ICMPv6 sockets: one smoltcp socket on every stack of the namespace.
//!
//! A raw ICMPv6 socket sees the ICMPv6 traffic of its whole network namespace (Linux
//! raw_v6_hashinfo is per netns), but a smoltcp socket belongs to one stack, so the socket used to
//! hear the default route's stack only (never lo, never a veth or a second NIC). Like `udpany`'s
//! wildcard servers it gets a mirror on every stack of its namespace, bound raw. The table entry
//! names one socket (the primary: what a send goes through); this table, keyed by the open file
//! description, names all of them, primary included. Receive, poll and the wake keys look at all;
//! a send to a destination on another stack makes that stack's socket the primary (`promote`).
//!
//! Lock order as `udpany`: SOCK_TABLES, then this leaf map, then one stack at a time — the map is
//! never held while a stack is locked.

use super::*;

fn new_socket(ofd: u32) -> Option<icmp::Socket<'static>> {
    let mut s = new_icmp_socket(16, 16384)?;
    s.bind(icmp::Endpoint::Raw).ok()?;
    icmpconn::apply(ofd, &mut s);
    Some(s)
}

/// Per description: the socket on each stack, primary included.
static MIRRORS: Mutex<alloc::collections::BTreeMap<u32, [Option<SocketHandle>; MIRROR_STACKS]>> =
    Mutex::new(alloc::collections::BTreeMap::new());

/// Namespace of each raw ICMP socket in MIRRORS, for a stack built after it (`adopt`).
static NSES: Mutex<crate::latestack::Registry<u16>> = Mutex::new(crate::latestack::Registry::new());

/// Stack `sid` was just built (wifi0, a veth): every raw ICMP socket of its namespace gets a
/// mirror there at once, not at the first send. Returns how many. Caller holds no net lock.
pub(crate) fn adopt(sid: Sid) -> usize {
    let snap = NSES.lock().snapshot();
    let n = crate::latestack::adopt(&snap, |ns| iface::ns_sids(*ns).contains(&sid),
        |ofd, _| match socket_on(ofd, sid) {
            Some(h) => { bind_unbound(ofd, sid, h); true }
            None => false,
        },
        |ofd| NSES.lock().contains(ofd), |_| {});
    // Whoever waits at one of them waits on the keys of the sockets it had.
    if n != 0 { sock_state_moved(&[KEY_ALL]); }
    n
}

/// The primary of `ofd` went with its stack: the socket that takes its place, one that is still there
/// (and on the interface it is bound to). None: no such socket. Caller holds SOCK_TABLES.
pub(crate) fn heir(ofd: u32) -> Option<(Sid, SocketHandle)> {
    of(ofd)?.iter().enumerate().find_map(|(sid, h)| h.map(|h| (sid as Sid, h)))
}

/// Stack `sid` was removed: its sockets went with it.
pub(crate) fn forget_sid(sid: Sid) {
    for hs in MIRRORS.lock().values_mut() { hs[sid as usize] = None; }
}

/// The per-stack sockets of description `ofd` (`None`: one stack only), stale ones dropped.
pub(crate) fn of(ofd: u32) -> Option<[Option<SocketHandle>; MIRROR_STACKS]> {
    if ofd == 0 { return None; }
    let mut hs = MIRRORS.lock().get(&ofd).copied()?;
    let dev = sock_opts(ofd).dev; // bound to an interface: the others' are not heard
    for (sid, h) in hs.iter_mut().enumerate() {
        let Some(x) = *h else { continue };
        let live = bounddev::allows(dev, sid as Sid) && stack_for(sid as Sid).as_ref().map_or(false, |s| s.socket_set.contains(x));
        if !live { *h = None; }
    }
    Some(hs)
}

/// Give a just-bound raw ICMPv6 socket (`primary` on `psid`) a socket on every other stack of `ns`.
pub(crate) fn create(ns: u16, ofd: u32, psid: Sid, primary: SocketHandle) {
    if ofd == 0 { return; }
    let mut hs = [None; MIRROR_STACKS];
    hs[psid as usize] = Some(primary);
    for sid in iface::ns_sids(ns) {
        if sid == psid { continue; }
        let mut stack = stack_for(sid);
        let Some(s) = stack.as_mut() else { continue };
        let Some(socket) = new_socket(ofd) else { continue };
        hs[sid as usize] = s.try_add_raw(socket);
    }
    MIRRORS.lock().insert(ofd, hs);
    NSES.lock().register(ofd, ns);
}

/// A raw ICMP socket made in a namespace that has no stack yet: no sockets, but registered, so the
/// first stack built there (`adopt`) becomes its primary.
pub(crate) fn create_pending(ns: u16, ofd: u32) {
    if ofd == 0 { return; }
    MIRRORS.lock().insert(ofd, [None; MIRROR_STACKS]);
    NSES.lock().register(ofd, ns);
}

/// The socket on `sid`, made when the stack has none yet (built after the socket). `None`: the
/// description has no mirrors, or the stack is gone.
pub(crate) fn socket_on(ofd: u32, sid: Sid) -> Option<SocketHandle> {
    let hs = of(ofd)?;
    if let Some(h) = hs[sid as usize] { return Some(h); }
    // One of an earlier stack `sid` gives its place up (two steps: the map is a leaf lock).
    let old = MIRRORS.lock().get(&ofd).and_then(|hs| hs[sid as usize]);
    let old = old.filter(|&h| !is_live(sid, h));
    let h = {
        let mut stack = stack_for(sid);
        let s = stack.as_mut()?;
        s.try_add_raw(new_socket(ofd)?)?
    };
    let kept = match MIRRORS.lock().get_mut(&ofd) {
        Some(hs) if hs[sid as usize].is_none() || hs[sid as usize] == old => { hs[sid as usize] = Some(h); true }
        _ => false,
    };
    if !kept {
        let mut stack = stack_for(sid);
        if let Some(s) = stack.as_mut() { release_inet_socket(s, h); }
        return None;
    }
    Some(h)
}

/// The description's last holder let go: every socket but the primary's (released by the caller
/// when `primary_sid` is named) goes. No lock held.
pub(crate) fn release(ofd: u32, primary_sid: Option<Sid>) {
    if ofd == 0 { return; }
    NSES.lock().unregister(ofd);
    let Some(hs) = MIRRORS.lock().remove(&ofd) else { return };
    for (sid, h) in hs.iter().enumerate() {
        let Some(h) = *h else { continue };
        if Some(sid as Sid) == primary_sid { continue; }
        let mut stack = stack_for(sid as Sid);
        if let Some(s) = stack.as_mut() {
            if s.socket_set.contains(h) { release_inet_socket(s, h); }
        }
    }
}

pub(crate) use crate::udpany::order;

/// A socket still `IcmpUnbound` (made before any stack existed, or its last one went) takes the mirror `h` on `sid` as its primary.
fn bind_unbound(ofd: u32, sid: Sid, h: SocketHandle) {
    let mut moved = None;
    {
        let mut tbls = SOCK_TABLES.lock();
        for t in tbls.iter_mut().filter(|t| t.in_use) {
            for e in t.socks.iter_mut().filter(|e| e.in_use && e.ofd == ofd) {
                if matches!(e.state, SockState::IcmpUnbound) {
                    e.state = SockState::IcmpBound { socket_handle: h, sid };
                    moved = Some(e.clone());
                }
            }
        }
        // A description shared between holders keeps one canonical row: bring it along.
        if let Some(e) = moved.as_ref() {
            if tbls.inet.contains_key(&ofd) { tbls.inet.insert(ofd, InetShared::of(e)); }
        }
    }
    if moved.is_some() { sock_state_moved(&[sock_state_key(ofd)]); }
}
