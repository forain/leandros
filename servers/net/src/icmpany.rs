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

fn new_socket() -> Option<icmp::Socket<'static>> {
    let rx = icmp::PacketBuffer::new(alloc::vec![icmp::PacketMetadata::EMPTY; 16], alloc::vec![0; 16384]);
    let tx = icmp::PacketBuffer::new(alloc::vec![icmp::PacketMetadata::EMPTY; 4], alloc::vec![0; 2048]);
    let mut s = icmp::Socket::new(rx, tx);
    s.bind(icmp::Endpoint::Raw).ok()?;
    Some(s)
}

/// Per description: the socket on each stack, primary included.
static MIRRORS: Mutex<alloc::collections::BTreeMap<u32, [Option<SocketHandle>; MAX_STACKS]>> =
    Mutex::new(alloc::collections::BTreeMap::new());

/// Namespace of each raw ICMP socket in MIRRORS, for a stack built after it (`adopt`).
static NSES: Mutex<crate::latestack::Registry<u16>> = Mutex::new(crate::latestack::Registry::new());

/// Stack `sid` was just built (wifi0, a veth): every raw ICMP socket of its namespace gets a
/// mirror there at once, not at the first send. Returns how many. Caller holds no net lock.
pub(crate) fn adopt(sid: Sid) -> usize {
    let snap = NSES.lock().snapshot();
    crate::latestack::adopt(&snap, |ns| iface::ns_sids(*ns).contains(&sid),
        |ofd, _| socket_on(ofd, sid).is_some(),
        |ofd| NSES.lock().contains(ofd), |_| {})
}

/// Stack `sid` was removed: its sockets went with it.
pub(crate) fn forget_sid(sid: Sid) {
    for hs in MIRRORS.lock().values_mut() { hs[sid as usize] = None; }
}

/// The per-stack sockets of description `ofd` (`None`: one stack only), stale ones dropped.
pub(crate) fn of(ofd: u32) -> Option<[Option<SocketHandle>; MAX_STACKS]> {
    if ofd == 0 { return None; }
    let mut hs = MIRRORS.lock().get(&ofd).copied()?;
    for (sid, h) in hs.iter_mut().enumerate() {
        let Some(x) = *h else { continue };
        let live = stack_for(sid as Sid).as_ref().map_or(false, |s| s.socket_set.contains(x));
        if !live { *h = None; }
    }
    Some(hs)
}

/// Give a just-bound raw ICMPv6 socket (`primary` on `psid`) a socket on every other stack of `ns`.
pub(crate) fn create(ns: u16, ofd: u32, psid: Sid, primary: SocketHandle) {
    if ofd == 0 { return; }
    let mut hs = [None; MAX_STACKS];
    hs[psid as usize] = Some(primary);
    for sid in iface::ns_sids(ns) {
        if sid == psid { continue; }
        let mut stack = stack_for(sid);
        let Some(s) = stack.as_mut() else { continue };
        let Some(socket) = new_socket() else { continue };
        hs[sid as usize] = Some(s.socket_set.add(socket));
    }
    MIRRORS.lock().insert(ofd, hs);
    NSES.lock().register(ofd, ns);
}

/// The socket on `sid`, made when the stack has none yet (built after the socket). `None`: the
/// description has no mirrors, or the stack is gone.
pub(crate) fn socket_on(ofd: u32, sid: Sid) -> Option<SocketHandle> {
    let hs = of(ofd)?;
    if let Some(h) = hs[sid as usize] { return Some(h); }
    let h = {
        let mut stack = stack_for(sid);
        let s = stack.as_mut()?;
        s.socket_set.add(new_socket()?)
    };
    let kept = match MIRRORS.lock().get_mut(&ofd) {
        Some(hs) if hs[sid as usize].is_none() => { hs[sid as usize] = Some(h); true }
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

/// Every (stack, socket), primary first.
pub(crate) fn order(hs: &[Option<SocketHandle>; MAX_STACKS], primary: (Sid, SocketHandle))
    -> alloc::vec::Vec<(Sid, SocketHandle)>
{
    let mut v = alloc::vec![primary];
    for (sid, h) in hs.iter().enumerate() {
        if let Some(h) = *h {
            if sid as Sid != primary.0 { v.push((sid as Sid, h)); }
        }
    }
    v
}
