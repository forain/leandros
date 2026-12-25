//! AF_NETLINK / NETLINK_ROUTE sockets: the per-description reply queue and the
//! bind/send/recv/poll entry points `lib.rs` calls first for such a socket.
//! The messages themselves are built by `rtnetlink`.
//!
//! The socket table entry is an ordinary `Unbound { domain: AF_NETLINK }`
//! one (so close/dup/fork/SCM_RIGHTS keep working); its state lives here,
//! keyed by the open file description. A request is answered when it is sent:
//! the reply datagrams are queued and the socket becomes readable.

use super::*;
use crate::rtnetlink as rt;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const NETLINK_KOBJECT_UEVENT: usize = 15;
const MSG_TRUNC_F: usize = 0x20;
const MAX_QUEUED: usize = 64;
/// Bytes that may wait in a socket before SO_RCVBUF is set.
const RCVBUF: usize = 212_992;
/// Bytes of answers longer than the receive buffer that may wait in all sockets of one user together.
const USER_WAITING: usize = 16 << 20;
/// What a waiting datagram costs besides its data.
const DGRAM_COST: usize = 64;
/// Most uevents a socket can queue, however large its receive buffer (`set_rcvbuf`).
const MAX_QUEUED_UEV: usize = 8192;

/// One queued datagram. Its address and credentials are the sender's: the kernel is port 0, pid 0, uid 0.
#[derive(Clone)]
struct Dgram { data: Arc<Vec<u8>>, from: u32, groups: u32, cred: Ucred }
impl Dgram { fn cost(&self) -> usize { self.data.capacity() + DGRAM_COST } }
impl From<Vec<u8>> for Dgram {
    fn from(d: Vec<u8>) -> Dgram { Dgram { data: Arc::new(d), from: 0, groups: 0, cred: Ucred { pid: 0, uid: 0, gid: 0 } } }
}

struct NlSock {
    pid: u32,
    /// `pid` is taken (bound, or used to send): no other socket of this protocol and namespace gets it.
    bound: bool,
    /// Uevents the socket can queue.
    cap: usize,
    /// Network namespace the socket was created in.
    ns: sched::ns::NsRef,
    /// Whoever opened the socket had CAP_NET_ADMIN over that namespace.
    opener_admin: bool,
    groups: u32,
    /// Netlink protocol (NETLINK_ROUTE or NETLINK_NETFILTER).
    proto: usize,
    /// connect(2) destination (pid, groups); only the kernel (pid 0) is meaningful.
    peer: Option<(u32, u32)>,
    q: VecDeque<Dgram>,
    /// What the queued datagrams cost (`Dgram::cost`).
    qbytes: usize,
    /// How much of that may wait (SO_RCVBUF, doubled as on Linux), and the user who pays for longer answers.
    rcvbuf: usize,
    uid: u32,
    /// SO_PASSCRED: recvmsg attaches the sender's credentials (the kernel's: pid 0, uid 0).
    passcred: bool,
    /// Bumped on every enqueue: the poll edge sequence.
    gen: u64,
    /// A uevent was dropped on queue overflow: the next recv fails once with ENOBUFS.
    overrun: bool,
}

/// RTMGRP_* bits a NETLINK_ROUTE socket can bind (or NETLINK_ADD_MEMBERSHIP
/// `RTNLGRP_n` = bit n-1) to receive IPv6 address / route notifications.
const GRP_IPV6_IFADDR: u32 = 1 << 8;
const GRP_IPV6_ROUTE: u32 = 1 << 10;
const GRP_LINK: u32 = 1;
const GRP_IPV4_IFADDR: u32 = 1 << 4;
const GRP_IPV4_ROUTE: u32 = 1 << 6;
const GRP_V6: u32 = GRP_IPV6_IFADDR | GRP_IPV6_ROUTE | GRP_LINK | GRP_IPV4_IFADDR | GRP_IPV4_ROUTE;

/// Last-seen IPv6 addresses/routes per namespace that has subscribers; the
/// diff against the live tables is what produces RTM_NEW/DELADDR/ROUTE
/// multicasts, so every source (static, SLAAC, vif, tun) notifies alike.
static SNAP: Mutex<BTreeMap<u16, Snap>> = Mutex::new(BTreeMap::new());
/// Links with their IFLA_INET6_FLAGS, v6 addresses/routes, v4 routes.
#[derive(Clone)]
struct Snap { a6: Vec<rt::A6>, r6: Vec<rt::R6>, links: Vec<(rt::Link, u32)>, r4: Vec<rt::RouteEnt> }
static V6_SUBS: AtomicU32 = AtomicU32::new(0);

static NL: Mutex<BTreeMap<u32, NlSock>> = Mutex::new(BTreeMap::new());
static NL_EVER: AtomicU32 = AtomicU32::new(0);

/// Does the calling task have CAP_NET_ADMIN over network namespace `ns`?
fn task_admin(ns: u16) -> bool { sched::caps::ns_capable_in(sched::ns::owner_userns(1, ns), 12) }

/// A new netlink description `ofd` owned by process `tgid`, the caller.
pub fn create(ofd: u32, tgid: u32, netns: u16, proto: usize) {
    let (opener_admin, uid) = (task_admin(netns), sched::ns::charged_uid());
    let mut m = NL.lock();
    m.retain(|&k, _| vfs::ofd::live(k));
    // Linux autobind: nl_portid is the pid as the creator sees it (task_tgid_vnr).
    // bwrap checks nlmsg_pid == getpid() inside its new pid namespace.
    let vn = sched::pidns::pidns_of(tgid);
    let portid = if vn != 0 { sched::pidns::to_v(vn, tgid) } else { tgid };
    m.insert(ofd, NlSock { pid: portid, bound: false, cap: MAX_QUEUED, ns: sched::ns::NsRef::get(netns), opener_admin, groups: 0, proto, peer: None, q: VecDeque::new(), qbytes: 0, rcvbuf: RCVBUF, uid, passcred: false, gen: 0, overrun: false });
    NL_EVER.store(1, Ordering::Release);
}

/// Is port `pid` free for socket `me` (Linux: one socket per port, protocol and network namespace)?
fn port_free(m: &BTreeMap<u32, NlSock>, me: u32, pid: u32) -> bool {
    let Some(s) = m.get(&me) else { return true };
    !m.iter().any(|(&k, o)| k != me && o.bound && o.pid == pid && o.proto == s.proto && o.ns.id() == s.ns.id() && vfs::ofd::live(k))
}

/// Linux `netlink_autobind`: the first socket of a process gets its pid as port, further ones a number that is no pid.
fn autobind(m: &mut BTreeMap<u32, NlSock>, ofd: u32) {
    static ROVER: AtomicU32 = AtomicU32::new(0u32.wrapping_sub(4097));
    let Some((mut pid, false)) = m.get(&ofd).map(|s| (s.pid, s.bound)) else { return };
    while !port_free(m, ofd, pid) { pid = ROVER.fetch_sub(1, Ordering::Relaxed) | 1 << 31; }
    if let Some(s) = m.get_mut(&ofd) { s.pid = pid; s.bound = true; }
}

/// Drop the netlink sockets whose description is gone (every holder closed or
/// exited). Their namespace reference is the last thing keeping a dead netns
/// (and its veth ends) alive, so the reaper calls this before it looks for
/// namespaces that died; `create` alone only pruned on the next new socket.
pub fn prune() {
    if NL_EVER.load(Ordering::Acquire) == 0 { return; }
    let dead: Vec<NlSock> = {
        let mut m = NL.lock();
        let ids: Vec<u32> = m.keys().copied().filter(|&k| !vfs::ofd::live(k)).collect();
        ids.into_iter().filter_map(|k| m.remove(&k)).collect()
    };
    drop(dead); // the references drop with no netlink lock held
}

/// The last holder of description `ofd`, a netlink socket's, closed it. No net lock held.
pub fn closed(ofd: u32) {
    let gone = NL.lock().remove(&ofd);
    drop(gone); // as in `prune`
}

/// The description of `fd` when it is a netlink socket.
pub fn of(pid: u32, fd: usize) -> Option<u32> {
    if NL_EVER.load(Ordering::Acquire) == 0 { return None; }
    let ofd = fd_ofd(pid, fd).filter(|&o| o != 0)?;
    if NL.lock().contains_key(&ofd) { Some(ofd) } else { None }
}

/// (readable, edge sequence) for poll.
pub fn poll_state(ofd: u32) -> (bool, u64) {
    NL.lock().get(&ofd).map_or((false, 0), |s| (!s.q.is_empty() || s.overrun, s.gen))
}

pub fn bind(ofd: u32, addr_ptr: usize, addrlen: usize) -> Message {
    if addrlen < 12 { return err_reply(-22); }
    let mut sa = [0u8; 12];
    if !ucopy_in(&mut sa, addr_ptr) { return err_reply(-14); }
    if u16::from_ne_bytes([sa[0], sa[1]]) as usize != rt::AF_NETLINK { return err_reply(-22); }
    let pid = u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]);
    let groups = u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]);
    {
        let mut m = NL.lock();
        if pid == 0 { autobind(&mut m, ofd); } else if !port_free(&m, ofd, pid) { return err_reply(-98); }
        if let Some(s) = m.get_mut(&ofd) {
            if pid != 0 && s.bound && s.pid != pid { return err_reply(-22); }
            if pid != 0 { s.pid = pid; s.bound = true; }
            s.groups = groups;
        }
    }
    note_subs();
    ok_reply()
}

pub fn connect(ofd: u32, addr_ptr: usize, addrlen: usize) -> Message {
    if addrlen < 12 { return err_reply(-22); }
    let mut sa = [0u8; 12];
    if !ucopy_in(&mut sa, addr_ptr) { return err_reply(-14); }
    if u16::from_ne_bytes([sa[0], sa[1]]) as usize != rt::AF_NETLINK { return err_reply(-97); }
    let pid = u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]);
    let groups = u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]);
    let mut m = NL.lock();
    autobind(&mut m, ofd);
    if let Some(s) = m.get_mut(&ofd) { s.peer = Some((pid, groups)); }
    ok_reply()
}

pub fn getpeername(ofd: u32, addr_ptr: usize, addrlen_ptr: usize) -> Message {
    // Without a peer it names the kernel, as on Linux.
    let Some((pid, groups)) = NL.lock().get(&ofd).map(|s| s.peer.unwrap_or((0, 0))) else { return err_reply(-9) };
    let sa = rt::sockaddr_nl(pid, groups);
    let cap = match sched::uaccess::read_user::<u32>(addrlen_ptr) { Some(c) => c as usize, None => return err_reply(-14) };
    if !ucopy_out(addr_ptr, &sa[..cap.min(12)]) || !wr_user(addrlen_ptr, 12u32) { return err_reply(-14); }
    ok_reply()
}

pub fn getsockname(ofd: u32, addr_ptr: usize, addrlen_ptr: usize) -> Message {
    let (pid, groups) = NL.lock().get(&ofd).map_or((0, 0), |s| (s.pid, s.groups));
    let sa = rt::sockaddr_nl(pid, groups);
    let cap = match sched::uaccess::read_user::<u32>(addrlen_ptr) { Some(c) => c as usize, None => return err_reply(-14) };
    if !ucopy_out(addr_ptr, &sa[..cap.min(12)]) || !wr_user(addrlen_ptr, 12u32) { return err_reply(-14); }
    ok_reply()
}

static NLTRACE: AtomicU8 = AtomicU8::new(0); // 0 unread, 1 off, 2 on

fn nltrace() -> bool {
    let mut v = NLTRACE.load(Ordering::Relaxed);
    if v == 0 {
        v = if drivers::nvidia_probe::cmdline_opt("net.nltrace") == Some(1) { 2 } else { 1 };
        NLTRACE.store(v, Ordering::Relaxed);
    }
    v == 2
}

fn trace_out(line: &str) {
    sched::conline::puts(line);
    sched::conline::puts("\n");
}

/// Attribute types at one level of `b` (nested ones as `t{..}` one level deep).
fn attr_list(b: &[u8], depth: u32) -> alloc::string::String {
    use alloc::format;
    let mut o = alloc::string::String::new();
    let mut p = 0usize;
    while p + 4 <= b.len() {
        let l = u16::from_ne_bytes([b[p], b[p + 1]]) as usize;
        let t = u16::from_ne_bytes([b[p + 2], b[p + 3]]);
        if l < 4 || p + l > b.len() { break; }
        let body = &b[p + 4..p + l];
        if !o.is_empty() { o.push(','); }
        if t & 0x8000 != 0 && depth == 0 {
            o.push_str(&format!("{}{{{}}}", t & 0x3fff, attr_list(body, 1)));
        } else if body.len() >= 1 && body.len() <= 16 && body.iter().take(body.len().saturating_sub(1)).all(|&c| (0x20..0x7f).contains(&c)) && body.last() == Some(&0) {
            o.push_str(&format!("{}=\"{}\"", t, core::str::from_utf8(&body[..body.len() - 1]).unwrap_or("?")));
        } else if body.len() == 4 {
            o.push_str(&format!("{}={}", t, u32::from_ne_bytes([body[0], body[1], body[2], body[3]])));
        } else {
            o.push_str(&format!("{}[{}]", t, body.len()));
        }
        p += (l + 3) & !3;
    }
    o
}

fn trace_req(data: &[u8], ns: u16, pid: u32) {
    use alloc::format;
    let mut off = 0usize;
    while off + 16 <= data.len() {
        let len = u32::from_ne_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        if len < 16 || off + len > data.len() { break; }
        let ty = u16::from_ne_bytes([data[off + 4], data[off + 5]]);
        let fl = u16::from_ne_bytes([data[off + 6], data[off + 7]]);
        let hdr = match ty { 16..=19 => 16, 20 | 21 => 8, 24 | 25 => 12, _ => 0 };
        let body = &data[off + 16..off + len];
        let fixed = body.get(..hdr.min(body.len())).unwrap_or(&[]);
        let attrs = if body.len() > hdr { attr_list(&body[hdr..], 0) } else { alloc::string::String::new() };
        let mut hx = alloc::string::String::new();
        for c in fixed { hx.push_str(&format!("{:02x}", c)); }
        trace_out(&format!("nltrace: ns={} pid={} REQ type={} flags={:#x} len={} fixed={} attrs=[{}]", ns, pid, ty, fl, len, hx, attrs));
        off += (len + 3) & !3;
    }
}

fn trace_rep(replies: &[Vec<u8>], ns: u16) {
    use alloc::format;
    for r in replies {
        if r.len() < 16 { continue; }
        let ty = u16::from_ne_bytes([r[4], r[5]]);
        if ty == 2 && r.len() >= 20 {
            trace_out(&format!("nltrace: ns={} REP ERROR errno={}", ns, i32::from_ne_bytes([r[16], r[17], r[18], r[19]])));
        } else {
            trace_out(&format!("nltrace: ns={} REP type={} len={}", ns, ty, r.len()));
        }
    }
}

/// Queue `d` for `s`. False when the queue is full or there is no memory.
fn enqueue(s: &mut NlSock, d: Dgram) -> bool {
    let bytes = s.qbytes + d.cost();
    let ok = s.q.len() < s.cap && bytes <= (s.cap * 768).max(RCVBUF) && s.q.try_reserve(1).is_ok();
    if ok { s.q.push_back(d); s.qbytes = bytes; s.gen += 1; }
    ok
}

/// Queue the answers `replies` for `ofd`. As on Linux a socket takes datagrams until more than its receive buffer waits; the
/// rest is lost and the next receive says ENOBUFS. Linux makes a long list piece by piece as it is read. Here it is made at
/// once, so one that finds the queue empty may be longer than the buffer, as far as its user has room for such.
fn answer(ofd: u32, replies: Vec<Vec<u8>>) {
    let mut d: Vec<Dgram> = Vec::new();
    let ok = d.try_reserve_exact(replies.len()).is_ok();
    if ok { d.extend(replies.into_iter().map(Dgram::from)); }
    let mut left = d.into_iter();
    let mut m = NL.lock();
    let Some((uid, empty, buf)) = m.get(&ofd).map(|s| (s.uid, s.q.is_empty(), s.rcvbuf)) else { return };
    let may = if empty && left.as_slice().iter().map(|d| d.cost()).sum::<usize>() > buf {
        let others: usize = m.values().filter(|s| s.uid == uid && s.qbytes > s.rcvbuf).map(|s| s.qbytes).sum();
        buf.max(USER_WAITING.saturating_sub(others))
    } else { buf };
    if let Some(s) = m.get_mut(&ofd) {
        if !ok || s.q.try_reserve(left.len()).is_err() { s.overrun = true; } else {
            while s.qbytes <= may {
                let Some(d) = left.next() else { break };
                s.qbytes += d.cost();
                s.q.push_back(d);
            }
            s.overrun |= left.len() != 0;
        }
        s.gen += 1;
    }
    drop(m);
    drop(left); // outside the lock
    sock_state_moved(&[sock_state_key(ofd)]);
}

/// A uevent from user space: udevd hands events to its workers (by port) and the finished ones to everybody who listens to
/// group 2 (libudev). As on Linux only CAP_NET_ADMIN over the network namespace may send, so a listener can believe the
/// credentials. A listener whose queue is full gets ENOBUFS at its next receive; a full queue of a single addressee is EAGAIN here.
fn uevent_send(ofd: u32, ns: u16, data: Vec<u8>, (port, groups): (u32, u32)) -> Message {
    let n = data.len() as u64;
    if (port, groups) == (0, 0) { return val_reply(n); } // to the kernel, which takes no requests here
    if !sched::caps::ns_capable_in(sched::ns::owner_userns(1, ns), 12) { return err_reply(-1); }
    let me = sched::current_pid();
    let cred = Ucred { pid: sched::tgid_of(me), uid: sched::ruid_of(me), gid: sched::rgid_of(me) };
    // Linux sends to the lowest group of the mask only.
    let group = groups & groups.wrapping_neg();
    let mut keys = Vec::new();
    let mut rc = 0;
    {
        let data = Arc::new(data);
        let mut m = NL.lock();
        autobind(&mut m, ofd);
        let from = m.get(&ofd).map_or(0, |s| s.pid);
        for (&k, s) in m.iter_mut() {
            if k == ofd || group == 0 || s.groups & group == 0 || s.proto != NETLINK_KOBJECT_UEVENT || s.ns.id() != ns { continue; }
            if !enqueue(s, Dgram { data: data.clone(), from, groups: group, cred }) { s.overrun = true; s.gen += 1; }
            if keys.try_reserve(1).is_ok() { keys.push(sock_state_key(k)); }
        }
        if port != 0 {
            let to = m.iter_mut().find(|(&k, s)| s.bound && s.pid == port && s.proto == NETLINK_KOBJECT_UEVENT && s.ns.id() == ns && vfs::ofd::live(k));
            match to {
                Some((&k, s)) => {
                    if !enqueue(s, Dgram { data, from, groups: 0, cred }) { rc = -11; }
                    if keys.try_reserve(1).is_ok() { keys.push(sock_state_key(k)); }
                }
                None => rc = -111, // ECONNREFUSED
            }
        }
    }
    if !keys.is_empty() { sock_state_moved(&keys); }
    if rc != 0 { err_reply(rc) } else { val_reply(n) }
}

/// Where a send goes, as (port, groups), and whether the send itself says so. As in Linux netlink_sendmsg an address is a
/// whole `sockaddr_nl` or EINVAL; without one it is the connected destination, else the kernel.
fn dest(ofd: u32, ptr: usize, len: usize) -> Result<((u32, u32), bool), i32> {
    if ptr == 0 || len == 0 { return Ok((NL.lock().get(&ofd).and_then(|s| s.peer).unwrap_or((0, 0)), false)); }
    if len < 12 { return Err(-22); }
    let mut sa = [0u8; 12];
    if !ucopy_in(&mut sa, ptr) { return Err(-14); }
    if u16::from_ne_bytes([sa[0], sa[1]]) as usize != rt::AF_NETLINK { return Err(-22); }
    Ok(((u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]), u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]])), true))
}

/// SO_RCVBUF / SO_RCVBUFFORCE (`force`) on a netlink socket: how much may wait, and how many uevents. A small one counts 768 bytes, as on Linux.
pub fn set_rcvbuf(ofd: u32, bytes: u32, force: bool) -> Message {
    let mut m = NL.lock();
    let Some(s) = m.get_mut(&ofd) else { return err_reply(-9) };
    if force && !sched::caps::ns_capable_in(0, 12) { return err_reply(-1); }
    let bytes = if force { bytes } else { bytes.min(212_992) } as usize;
    s.rcvbuf = (bytes * 2).max(2304);
    s.cap = (bytes * 2 / 768).clamp(MAX_QUEUED, MAX_QUEUED_UEV);
    ok_reply()
}

/// A request arrived: queue the replies and wake pollers. Returns the length.
/// `named`: the send gave the destination `to` itself.
fn send(ofd: u32, data: Vec<u8>, (to, named): ((u32, u32), bool)) -> Message {
    let (pid, ns, proto, opener_admin) = {
        let mut m = NL.lock();
        autobind(&mut m, ofd);
        match m.get(&ofd) { Some(s) => (s.pid, s.ns.id(), s.proto, s.opener_admin), None => return err_reply(-9) }
    };
    if proto == NETLINK_KOBJECT_UEVENT { return uevent_send(ofd, ns, data, to); }
    let data = &data[..];
    // A change needs the rights of the sender and, unless the send names its
    // destination, of the opener of the socket, which may have been handed on
    // (Linux __netlink_ns_capable, NETLINK_SKB_DST).
    let admin = (named || opener_admin) && task_admin(ns);
    if proto == crate::nfnl::NETLINK_NETFILTER {
        let Ok(replies) = crate::nfnl::handle(ns, pid, admin, data) else { return err_reply(-105) };
        if nltrace() {
            use alloc::format;
            for (tag, d) in core::iter::once(("REQ", data)).chain(replies.iter().map(|r| ("REP", &r[..]))) {
                let mut hx = alloc::string::String::new();
                for c in d.iter().take(300) { hx.push_str(&format!("{:02x}", c)); }
                trace_out(&format!("nfnl {} {} {}", tag, d.len(), hx));
            }
        }
        answer(ofd, replies);
        return val_reply(data.len() as u64);
    }
    if matches!(proto, crate::nldiag::NETLINK_GENERIC | crate::nldiag::NETLINK_SOCK_DIAG) {
        // Read it before more is asked for: there is no room for an answer.
        if NL.lock().get(&ofd).is_some_and(|s| s.qbytes > s.rcvbuf) { return err_reply(-105); }
        let replies = if proto == crate::nldiag::NETLINK_GENERIC { crate::nldiag::generic(data, pid, &crate::procnet::LinksOf(ns)) } else {
            crate::nldiag::sock_diag(data, pid, &crate::procnet::SocketsOf(ns))
        };
        let Ok(replies) = replies else { return err_reply(-105) };
        if !replies.is_empty() { answer(ofd, replies); }
        return val_reply(data.len() as u64);
    }
    crate::vif::daemon_pass(); // reap veth pairs of namespaces that died
    let links = rt::current_links(ns);
    let routes = rt::current_routes(ns);
    let lo_set = |up: bool| { if ns == 0 { false } else { sched::ns::set_lo_admin_up(ns, up); true } };
    let (mut addrs6, mut routes6) = if ns == 0 { (crate::ip6::addrs6(), crate::ip6::routes6()) } else { (crate::ip6::lo_addrs6(ns), alloc::vec::Vec::new()) };
    addrs6.extend(crate::tunbe::addrs6(ns));
    routes6.extend(crate::tunbe::routes6(ns));
    let env = rt::Env { addrs6: &addrs6, routes6: &routes6, route6: &|d| if ns == 0 { crate::ip6::lookup6(d) } else { None }, links: &links, rules: &|| crate::vif::rules_of(ns), routes: &routes, route: &|d| if ns == 0 { rt::route_lookup(d) } else { None }, lo_set: &lo_set, neighs: &|| crate::procstat::neighbours(ns),
        apply: &|op| crate::tunbe::rtnl_apply(ns, op),
        admin };
    let tr = nltrace();
    if tr { trace_req(data, ns, pid); }
    let replies = rt::handle_request_env(data, pid, &env);
    if tr { trace_rep(&replies, ns); }
    if !replies.is_empty() { answer(ofd, replies); }
    poll_notify();
    val_reply(data.len() as u64)
}

/// The largest value SO_SNDBUFFORCE takes (Linux has no limit): a request is copied into the kernel in one piece.
pub const SNDBUF_FORCED_MAX: u32 = 16 << 20;
/// The longest request one send takes: Linux netlink_sendmsg's `sk_sndbuf - 32`.
fn max_req(ofd: u32) -> usize { unix_sndbuf(ofd).saturating_sub(32) }

pub fn send_buf(ofd: u32, buf_ptr: usize, len: usize, addr_ptr: usize, addrlen: usize) -> Message {
    if len > max_req(ofd) { return err_reply(-90); }
    let to = match dest(ofd, addr_ptr, addrlen) { Ok(t) => t, Err(e) => return err_reply(e) };
    let Some(mut data) = crate::try_zeroed_vec(len) else { return err_reply(-105) };
    if !dcopy_in(&mut data, buf_ptr) { return err_reply(-14); }
    send(ofd, data, to)
}

pub fn send_msg(ofd: u32, msghdr_ptr: usize) -> Message {
    let name = match (rd_usize(msghdr_ptr), sched::uaccess::read_user::<u32>(msghdr_ptr + 8)) { (Ok(p), Some(l)) => (p, l as usize), _ => return err_reply(-14) };
    let to = match dest(ofd, name.0, name.1) { Ok(t) => t, Err(e) => return err_reply(e) };
    let iov_ptr = match rd_usize(msghdr_ptr + 16) { Ok(v) => v, Err(_) => return err_reply(-14) };
    let iovcnt = match rd_usize(msghdr_ptr + 24) { Ok(v) => v, Err(_) => return err_reply(-14) };
    // Nothing in them is used, but they must be readable (Linux ____sys_sendmsg).
    let (Ok(cp), Ok(cl)) = (rd_usize(msghdr_ptr + 32), rd_usize(msghdr_ptr + 40)) else { return err_reply(-14) };
    if let Err(e) = crate::read_control(cp, cl) { return err_reply(e); }
    let max = max_req(ofd);
    match gather_iovs(iov_ptr, iovcnt, None, |t| t <= max) {
        Ok(data) => send(ofd, data, to),
        Err(e) => err_reply(e),
    }
}

/// The next datagram (a copy; `peek` leaves it queued), or -EAGAIN.
fn next(ofd: u32, peek: bool) -> Result<Dgram, i32> {
    let mut m = NL.lock();
    let s = m.get_mut(&ofd).ok_or(-9)?;
    if s.overrun { s.overrun = false; return Err(-105); }
    if peek { return s.q.front().cloned().ok_or(-11); }
    let d = s.q.pop_front().ok_or(-11)?;
    s.qbytes = s.qbytes.saturating_sub(d.cost());
    Ok(d)
}

pub fn recv(ofd: u32, buf_ptr: usize, len: usize, addr_ptr: usize, addrlen_ptr: usize, flags: usize) -> Message {
    let g = match next(ofd, flags & MSG_PEEK != 0) { Ok(d) => d, Err(e) => return err_reply(e) };
    let d = &g.data;
    let n = d.len().min(len);
    if n > 0 && !dcopy_out(buf_ptr, &d[..n]) { return err_reply(-14); }
    if addr_ptr != 0 && addrlen_ptr != 0 {
        let sa = rt::sockaddr_nl(g.from, g.groups);
        let cap = sched::uaccess::read_user::<u32>(addrlen_ptr).unwrap_or(0) as usize;
        if !ucopy_out(addr_ptr, &sa[..cap.min(12)]) || !wr_user(addrlen_ptr, 12u32) { return err_reply(-14); }
    }
    val_reply(if flags & MSG_TRUNC_F != 0 { d.len() } else { n } as u64)
}

pub fn recv_msg(ofd: u32, msghdr_ptr: usize, flags: usize) -> Message {
    let rd = |o: usize| rd_usize(msghdr_ptr + o);
    let (name_ptr, iov_ptr, iovcnt) = match (rd(0), rd(16), rd(24)) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c), _ => return err_reply(-14),
    };
    // Before a datagram is taken: a bad vector must not lose it.
    let iovs = match read_iovs(iov_ptr, iovcnt) { Ok(v) => v, Err(e) => return err_reply(e) };
    let g = match next(ofd, flags & MSG_PEEK != 0) { Ok(d) => d, Err(e) => return err_reply(e) };
    let d = &g.data;
    let mut off = 0usize;
    for &(b, l) in iovs.iter() {
        if off >= d.len() { break; }
        let k = l.min(d.len() - off);
        if k > 0 && !ucopy_out(b, &d[off..off + k]) { return err_reply(-14); }
        off += k;
    }
    if name_ptr != 0 {
        let cap = sched::uaccess::read_user::<u32>(msghdr_ptr + 8).unwrap_or(0) as usize;
        let sa = rt::sockaddr_nl(g.from, g.groups);
        if !ucopy_out(name_ptr, &sa[..cap.min(12)]) || !wr_user(msghdr_ptr + 8, 12u32) { return err_reply(-14); }
    }
    let truncated = off < d.len();
    let mut ctl = 0usize;
    let mut ctrunc = false;
    if NL.lock().get(&ofd).map_or(false, |s| s.passcred) {
        // struct cmsghdr { len=CMSG_LEN(12), SOL_SOCKET, SCM_CREDENTIALS } + struct ucred, in the ids of the receiver's
        // namespaces (all 0: sent by the kernel).
        let (cptr, ccap) = (rd(32).unwrap_or(0), rd(40).unwrap_or(0));
        if cptr != 0 && ccap >= 28 {
            let mut c = [0u8; 28];
            c[..8].copy_from_slice(&28usize.to_ne_bytes());
            c[8..12].copy_from_slice(&1i32.to_ne_bytes());
            c[12..16].copy_from_slice(&2i32.to_ne_bytes());
            let vn = sched::pidns::pidns_of(sched::current_pid());
            let pid = if vn != 0 && g.cred.pid != 0 { sched::pidns::to_v(vn, g.cred.pid) } else { g.cred.pid };
            c[16..20].copy_from_slice(&pid.to_ne_bytes());
            c[20..24].copy_from_slice(&sched::ns::view_id(0, g.cred.uid).to_ne_bytes());
            c[24..28].copy_from_slice(&sched::ns::view_id(1, g.cred.gid).to_ne_bytes());
            if ucopy_out(cptr, &c) { ctl = if ccap >= 32 { 32 } else { 28 }; }
        } else { ctrunc = true; }
    }
    unsafe { write_msg_tail(msghdr_ptr, ctl, (if truncated { MSG_TRUNC } else { 0 }) | if ctrunc { 8 } else { 0 }); }
    val_reply(if flags & MSG_TRUNC_F != 0 { d.len() } else { off } as u64)
}

/// SO_PASSCRED on a netlink socket.
pub fn set_passcred(ofd: u32, on: bool) {
    if let Some(s) = NL.lock().get_mut(&ofd) { s.passcred = on; }
}

/// Multicast one encoded kernel uevent to the init-namespace sockets bound to group 1.
pub fn uevent_deliver(msg: &[u8]) {
    let mut keys = Vec::new();
    let Some(msg) = try_copy(msg) else { return };
    let msg = Dgram { groups: 1, ..Dgram::from(msg) };
    {
        let mut m = NL.lock();
        for (&ofd, s) in m.iter_mut() {
            if s.proto != NETLINK_KOBJECT_UEVENT || s.groups & 1 == 0 { continue; }
            // init netns and netns owned by the init userns (rootful containers); rootless ones get none.
            let id = s.ns.id();
            if id != 0 && sched::ns::owner_userns(2, id) != 0 { continue; }
            // No memory counts as an overrun: the reader gets ENOBUFS and knows it missed one (Linux).
            if !enqueue(s, msg.clone()) { s.overrun = true; s.gen += 1; }
            keys.push(sock_state_key(ofd));
        }
    }
    if !keys.is_empty() { sock_state_moved(&keys); }
}

/// NETLINK_ADD_MEMBERSHIP (1) / NETLINK_DROP_MEMBERSHIP (2) on a netlink socket.
pub fn membership(ofd: u32, optname: usize, grp: u32) -> Message {
    if grp == 0 || grp > 31 { return err_reply(-22); }
    if let Some(s) = NL.lock().get_mut(&ofd) {
        match optname {
            1 => s.groups |= 1 << (grp - 1),
            2 => s.groups &= !(1 << (grp - 1)),
            _ => {}
        }
    }
    note_subs();
    ok_reply()
}

/// Recount the IPv6 subscribers and baseline the namespaces that gained one.
fn note_subs() {
    let nss: Vec<u16> = NL.lock().values().filter(|s| s.proto == rt::NETLINK_ROUTE && s.groups & GRP_V6 != 0).map(|s| s.ns.id()).collect();
    V6_SUBS.store(nss.len() as u32, Ordering::Release);
    let mut snap = SNAP.lock();
    snap.retain(|k, _| nss.contains(k));
    drop(snap);
    for ns in nss {
        if !SNAP.lock().contains_key(&ns) { let cur = live6(ns); SNAP.lock().insert(ns, cur); }
    }
}

fn live6(ns: u16) -> Snap {
    let (mut a, mut r) = if ns == 0 { (crate::ip6::addrs6(), crate::ip6::routes6()) } else { (crate::ip6::lo_addrs6(ns), Vec::new()) };
    a.extend(crate::tunbe::addrs6(ns));
    r.extend(crate::tunbe::routes6(ns));
    let links = rt::current_links(ns).into_iter().map(|l| { let f = rt::inet6_flags(&a, l.index); (l, f) }).collect();
    Snap { a6: a, r6: r, links, r4: rt::current_routes(ns) }
}

/// A link compared without its IPv4 addresses (those are address events).
fn link_key(l: &rt::Link) -> rt::Link { let mut k = l.clone(); k.addr = None; k.more = Vec::new(); k }

fn with_hdr(mut m: Vec<u8>, ty: u16) -> Vec<u8> {
    m[4..6].copy_from_slice(&ty.to_ne_bytes());
    m[6..8].copy_from_slice(&0u16.to_ne_bytes()); // not part of a dump
    m
}

/// Multicast the IPv6 address / route changes since the last call to the
/// subscribed sockets. Cheap when nobody listens; called from the net daemon
/// loop and right after a request that may have changed state.
pub fn poll_notify() {
    if V6_SUBS.load(Ordering::Acquire) == 0 { return; }
    let nss: Vec<u16> = SNAP.lock().keys().copied().collect();
    for ns in nss {
        let cur = live6(ns);
        let old = match SNAP.lock().get(&ns) { Some(x) => x.clone(), None => continue };
        let (olda, oldr) = (&old.a6, &old.r6);
        let same_links = old.links.len() == cur.links.len()
            && old.links.iter().zip(&cur.links).all(|(o, c)| link_key(&o.0) == link_key(&c.0) && o.0.addrs().eq(c.0.addrs()) && o.1 == c.1);
        if cur.a6 == old.a6 && cur.r6 == old.r6 && cur.r4 == old.r4 && same_links { continue; }
        let name = |i: u32| cur.links.iter().chain(old.links.iter()).find(|l| l.0.index == i).map_or(alloc::string::String::new(), |l| l.0.name.clone());
        let mut ev: Vec<(u32, Vec<u8>)> = Vec::new();
        // Links: DELLINK for the gone, NEWLINK for the new or changed (flags, state, IFLA_INET6_FLAGS).
        for (o, f) in &old.links { if !cur.links.iter().any(|c| c.0.index == o.index) { ev.push((GRP_LINK, with_hdr(rt::link_msg(o, *f, 0, 0), 17))); } }
        for (c, f) in &cur.links {
            let was = old.links.iter().find(|o| o.0.index == c.index);
            if was.map_or(true, |o| link_key(&o.0) != link_key(c) || o.1 != *f) { ev.push((GRP_LINK, with_hdr(rt::link_msg(c, *f, 0, 0), 16))); }
        }
        // IPv4 addresses.
        for (o, _) in &old.links {
            for (a, p) in o.addrs() {
                if !cur.links.iter().any(|c| c.0.index == o.index && c.0.addrs().any(|x| x == (a, p))) { ev.push((GRP_IPV4_IFADDR, with_hdr(rt::addr_msg(o, a, p, 0, 0), 21))); }
            }
        }
        for (c, _) in &cur.links {
            for (a, p) in c.addrs() {
                if !old.links.iter().any(|o| o.0.index == c.index && o.0.addrs().any(|x| x == (a, p))) { ev.push((GRP_IPV4_IFADDR, with_hdr(rt::addr_msg(c, a, p, 0, 0), 20))); }
            }
        }
        for r in &old.r4 { if !cur.r4.contains(r) { ev.push((GRP_IPV4_ROUTE, with_hdr(rt::route_ent_msg(r, 0, 0), 25))); } }
        for r in &cur.r4 { if !old.r4.contains(r) { ev.push((GRP_IPV4_ROUTE, with_hdr(rt::route_ent_msg(r, 0, 0), 24))); } }
        // IPv6: a flag change of a kept address (tentative -> permanent) re-announces it.
        for a in olda { if !cur.a6.iter().any(|c| c.index == a.index && c.addr == a.addr && c.prefix == a.prefix) { ev.push((GRP_IPV6_IFADDR, with_hdr(rt::addr6_msg(a, &name(a.index), 0, 0), 21))); } }
        for a in &cur.a6 { if !olda.contains(a) { ev.push((GRP_IPV6_IFADDR, with_hdr(rt::addr6_msg(a, &name(a.index), 0, 0), 20))); } }
        for r in oldr { if !cur.r6.contains(r) { ev.push((GRP_IPV6_ROUTE, with_hdr(rt::route6_msg(r, 0, 0, false, None), 25))); } }
        for r in &cur.r6 { if !oldr.contains(r) { ev.push((GRP_IPV6_ROUTE, with_hdr(rt::route6_msg(r, 0, 0, false, None), 24))); } }
        SNAP.lock().insert(ns, cur);
        let ev: Vec<(u32, Dgram)> = ev.into_iter().map(|(g, m)| (g, Dgram::from(m))).collect();
        let mut keys = Vec::new();
        {
            let mut m = NL.lock();
            for (&ofd, s) in m.iter_mut() {
                if s.proto != rt::NETLINK_ROUTE || s.ns.id() != ns { continue; }
                let mut got = false;
                for (g, msg) in &ev {
                    if s.groups & g != 0 && s.q.len() < MAX_QUEUED { s.qbytes += msg.cost(); s.q.push_back(msg.clone()); got = true; }
                }
                if got { s.gen += 1; keys.push(sock_state_key(ofd)); }
            }
        }
        if !keys.is_empty() { sock_state_moved(&keys); }
    }
}
