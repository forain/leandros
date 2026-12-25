//! AF_PACKET sockets: link-layer frames of the interfaces of one network namespace.
//!
//! As for netlink (`nlsock`), the socket table entry is an ordinary `Unbound { domain: AF_PACKET }` one and the
//! state lives here, keyed by the open file description.
//!
//! Frames come from taps ([`tap`]) where an interface receives or sends one: the NIC passes of the daemon, the
//! virtual interfaces (`tunbe::poll_all`), bridge ports (`l2::out_port`) and the loopback device. While no socket
//! of the interface's namespace wants frames a tap is one relaxed load ([`on`]).
//!
//! Locks: a tap may run with a stack lock or `VIFS` held. After those comes the namespace's list ([`LISTS`]), then a
//! socket's own lock, and nothing but the allocator is taken under it. [`ALL`] is held for a lookup only, with no
//! other lock. Wakes are left to the daemon ([`daemon_pass`]). User memory is never touched under any of them.
//!
//! Any user can have a network namespace with sockets of its own, so each has a share of them ([`Place`]) and of the
//! filters that run on every frame ([`Filter`]), and one namespace's sockets cost the frames of another nothing.

use super::*;
use crate::pktring::{self, Put, Ring};
use crate::tunbe::Xmit;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use sched::share::{Limits, Payer, Shares};
use alloc::vec::Vec;
use core::sync::atomic::AtomicUsize;
use sched::uaccess::read_user;
use sockfilter::Insn;

const SOL_PACKET: usize = 263;
const ETH_P_ALL: u16 = 3;
const SLL_LEN: usize = 20;
const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const ARPHRD_NONE: u16 = 0xfffe;
/// sll_pkttype.
const HOST: u8 = 0;
const BROADCAST: u8 = 1;
const MULTICAST: u8 = 2;
const OTHERHOST: u8 = 3;
const OUTGOING: u8 = 4;
/// Linux's rmem_default and rmem_max.
const RCVBUF: usize = 212_992;
const RCVBUF_FORCE_MAX: usize = 16 << 20;
/// What a queued packet counts for besides its bytes.
const OVERHEAD: usize = 256;
/// Frames waiting for the daemon to give them to a NIC.
const TXQ_CAP: usize = 256;
/// Frames waiting for a loopback stack when no socket may add another.
const LOQ_CAP: usize = 256;
const MEMBERSHIPS_MAX: usize = 64;
/// Sockets of all users together, and of one that isn't privileged.
const SOCKETS: Limits = Limits { max: 4096, reserve: 1024, share: 256 };
/// Filter instructions, in units of [`FILTER_UNIT`]: 65536 for one user.
const FILTERS: Limits = Limits { max: 16384, reserve: 4096, share: 1024 };
const FILTER_UNIT: usize = 64;
/// An `ifindex` no interface has: that of a socket whose interface is gone.
const GONE: u32 = u32::MAX;

/// The link layer an interface shows. A tun device has none: `ll` of its frames only tells the protocol.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hat { Ether, Loopback, None }

impl Hat {
    fn arphrd(self) -> u16 { match self { Hat::Ether => ARPHRD_ETHER, Hat::Loopback => ARPHRD_LOOPBACK, Hat::None => ARPHRD_NONE } }
}

/// The interface of a tapped frame.
#[derive(Clone, Copy)]
pub(crate) struct At { pub ns: u16, pub ifindex: u32, pub hat: Hat, pub mac: [u8; 6], /** A bridge port. */ pub port: bool }

struct Pkt {
    data: Vec<u8>,
    /// Length on the wire (as this socket type counts it); `data` may be cut by the filter.
    wire: u32,
    /// Where the network header starts in `data`.
    net: u16,
    proto: u16,
    ifindex: u32,
    hatype: u16,
    pkttype: u8,
    halen: u8,
    src: [u8; 6],
    /// Realtime clock, ns.
    ts: u64,
}

struct Member { ifindex: u32, ty: u16, addr: [u8; 8], alen: u16, n: u32 }

struct Sock {
    ofd: u32,
    ns: sched::ns::NsRef,
    uid: u32,
    /// In its namespace's list, and never again; both change under that list's lock.
    listed: AtomicBool,
    gone: AtomicBool,
    s: Mutex<PktSock>,
    _place: Place,
}

struct PktSock {
    /// As in [`Sock`].
    ns: u16,
    raw: bool,
    /// Ethertype, host order; 0: no frames.
    proto: u16,
    /// 0: every interface.
    ifindex: u32,
    /// The bound interface was up when it was last looked at.
    up: bool,
    /// Pending error (an errno), reported once.
    err: i32,
    filter: Option<Filter>,
    filter_locked: bool,
    q: VecDeque<Pkt>,
    bytes: usize,
    limit: usize,
    packets: u32,
    drops: u32,
    auxdata: bool,
    ignore_outgoing: bool,
    /// SO_TIMESTAMP (1) or SO_TIMESTAMPNS (2).
    stamp: u8,
    members: Vec<Member>,
    /// PACKET_VERSION and PACKET_RESERVE, for the next ring.
    version: u32,
    reserve: u32,
    /// With a ring, packets go there and not to `q`.
    ring: Option<Ring>,
    /// Counts what makes the socket readable: the poll edge sequence.
    gen: u64,
    /// Its pollers have a wake to come.
    moved: bool,
}

/// Every socket, by description.
static ALL: Mutex<Vec<Arc<Sock>>> = Mutex::new(Vec::new());
/// Length of `ALL`.
static OPEN: AtomicUsize = AtomicUsize::new(0);
/// Sockets that have a protocol, i.e. may want a frame: the host's, and the others spread by namespace.
static LISTS: [Mutex<Vec<Arc<Sock>>>; 64] = [const { Mutex::new(Vec::new()) }; 64];
/// Namespaces with a socket in `LISTS`.
static WANT: [AtomicU64; sched::ns::NS_MAX / 64] = [const { AtomicU64::new(0) }; sched::ns::NS_MAX / 64];
/// When the daemon has to close a ring's open block, as of its last pass.
static DUE: AtomicU64 = AtomicU64::new(u64::MAX);
static TXQ: Mutex<VecDeque<(u8, Vec<u8>)>> = Mutex::new(VecDeque::new());
static TXQ_N: AtomicUsize = AtomicUsize::new(0);
static PLACES: Mutex<Shares> = Mutex::new(Shares::new());
static FILTER_UNITS: Mutex<Shares> = Mutex::new(Shares::new());

/// A user's place in the table, given back when this goes.
struct Place(u32);
impl Place {
    fn take(p: Payer) -> Option<Place> {
        let mut v = PLACES.lock();
        if SOCKETS.check(p, v.of(p.uid), v.total()).is_err() || !v.add(p.uid) { return None; }
        Some(Place(p.uid))
    }
}
impl Drop for Place { fn drop(&mut self) { PLACES.lock().sub(self.0); } }

/// A socket's filter, whose length counts for the user who attached it until this goes.
struct Filter { code: Vec<Insn>, uid: u32, units: usize }
impl Filter {
    fn new(code: Vec<Insn>, p: Payer) -> Option<Filter> {
        let mut f = Filter { uid: p.uid, units: 0, code };
        let want = f.code.len().div_ceil(FILTER_UNIT);
        {
            let mut v = FILTER_UNITS.lock();
            if FILTERS.check(p, v.of(p.uid) + want - 1, v.total() + want - 1).is_err() { return None; }
            while f.units < want && v.add(p.uid) { f.units += 1; }
        }
        (f.units == want).then_some(f)
    }
}
impl Drop for Filter {
    fn drop(&mut self) {
        let mut v = FILTER_UNITS.lock();
        for _ in 0..self.units { v.sub(self.uid); }
    }
}

/// A frame of namespace `ns` may interest someone: the gate before every [`tap`].
#[inline(always)]
pub(crate) fn on(ns: u16) -> bool { WANT[ns as usize / 64].load(Ordering::Relaxed) >> (ns % 64) & 1 != 0 }

/// The host's namespace has a list for itself.
fn list_of(ns: u16) -> &'static Mutex<Vec<Arc<Sock>>> { &LISTS[if ns == 0 { 0 } else { 1 + ns as usize % (LISTS.len() - 1) }] }

/// A socket in use by a call. A killed task runs on until it is given back, or the socket would stay for good.
struct Ref(Arc<Sock>, #[allow(dead_code)] sched::ksync::MustFinish);
impl core::ops::Deref for Ref { type Target = Sock; fn deref(&self) -> &Sock { &self.0 } }

fn find(ofd: u32) -> Option<Ref> {
    let end = sched::ksync::MustFinish::new();
    let v = ALL.lock();
    let i = v.binary_search_by_key(&ofd, |k| k.ofd).ok()?;
    Some(Ref(v[i].clone(), end))
}

/// The first socket with a description after `ofd`: a walk over all of them that holds no lock between two.
fn after(ofd: u32) -> Option<Ref> {
    let end = sched::ksync::MustFinish::new();
    let v = ALL.lock();
    let k = v.get(v.partition_point(|k| k.ofd <= ofd))?;
    Some(Ref(k.clone(), end))
}

fn with<R>(ofd: u32, f: impl FnOnce(&mut PktSock) -> R) -> Option<R> { find(ofd).map(|k| f(&mut k.s.lock())) }

/// Offer frames to `k` from now on. False: no memory.
fn list(k: &Arc<Sock>) -> bool {
    let ns = k.ns.id();
    let mut v = list_of(ns).lock();
    if k.listed.load(Ordering::Relaxed) || k.gone.load(Ordering::Relaxed) { return true; }
    if v.try_reserve(1).is_err() { return false; }
    v.push(k.clone());
    k.listed.store(true, Ordering::Relaxed);
    WANT[ns as usize / 64].fetch_or(1 << (ns % 64), Ordering::Release);
    true
}

// ── sockets ──────────────────────────────────────────────────────────────────

/// State for the new description `ofd` in namespace `ns`; false without memory for it, or if the user has its share.
pub(crate) fn create(ofd: u32, pid: u32, ns: u16, raw: bool, proto_be: u16) -> bool {
    // A killed task runs on until the socket is in the table or everything is given back.
    let _end = sched::ksync::MustFinish::new();
    let payer = sched::cred::payer();
    let Some(place) = Place::take(payer).or_else(|| { prune(); Place::take(payer) }) else { return false };
    let proto = u16::from_be(proto_be);
    let k = Arc::new(Sock {
        ofd, ns: sched::ns::NsRef::get(ns), uid: sched::euid_of(pid), listed: AtomicBool::new(false), gone: AtomicBool::new(false), _place: place,
        s: Mutex::new(PktSock {
            ns, raw, proto, ifindex: 0, up: true, err: 0,
            filter: None, filter_locked: false, q: VecDeque::new(), bytes: 0, limit: RCVBUF, packets: 0, drops: 0,
            auxdata: false, ignore_outgoing: false, stamp: 0, members: Vec::new(), version: 0, reserve: 0, ring: None, gen: 0, moved: false,
        }),
    });
    {
        let mut v = ALL.lock();
        if v.try_reserve(1).is_err() { return false; }
        let i = v.partition_point(|x| x.ofd < ofd);
        v.insert(i, k.clone());
        OPEN.store(v.len(), Ordering::Release);
    }
    if proto != 0 && !list(&k) { remove(ofd); return false; }
    true
}

/// Take socket `ofd` out of the tables. What it holds is freed with no lock held.
fn remove(ofd: u32) {
    let k = {
        let mut v = ALL.lock();
        let Ok(i) = v.binary_search_by_key(&ofd, |k| k.ofd) else { return };
        let k = v.remove(i);
        OPEN.store(v.len(), Ordering::Release);
        k
    };
    let ns = k.ns.id();
    let listed = {
        let mut v = list_of(ns).lock();
        k.gone.store(true, Ordering::Relaxed);
        let x = v.iter().position(|x| Arc::ptr_eq(x, &k)).map(|i| v.swap_remove(i));
        if x.is_some() && !v.iter().any(|x| x.ns.id() == ns) { WANT[ns as usize / 64].fetch_and(!(1 << (ns % 64)), Ordering::Release); }
        x
    };
    drop((listed, k));
}

/// A reference to description `ofd` is gone: if it was the last one of a packet socket, so is that.
pub(crate) fn closed(ofd: u32) {
    if OPEN.load(Ordering::Acquire) == 0 || vfs::ofd::live(ofd) { return; }
    let _end = sched::ksync::MustFinish::new();
    remove(ofd);
}

/// Drop the sockets whose description went without `closed`. Called by the daemon, and by `create` for a user at its share.
pub(crate) fn prune() {
    if OPEN.load(Ordering::Acquire) == 0 { return; }
    let mut at = 0;
    while let Some(k) = after(at) {
        at = k.ofd;
        drop(k);
        if !vfs::ofd::live(at) { remove(at); }
    }
}

/// The description of `fd` when it is a packet socket.
pub(crate) fn of(pid: u32, fd: usize) -> Option<u32> {
    if OPEN.load(Ordering::Acquire) == 0 { return None; }
    sock_entry(pid, fd).filter(|e| e.domain as usize == AF_PACKET).map(|e| e.ofd)
}

/// (readable, pending error, edge sequence) for poll.
pub(crate) fn poll_state(ofd: u32) -> (bool, bool, u64) {
    with(ofd, |s| (!s.q.is_empty() || s.err != 0 || s.ring.as_ref().is_some_and(|r| r.readable()), s.err != 0, s.gen)).unwrap_or((false, false, 0))
}

/// FIONREAD: the length of the next packet.
pub(crate) fn next_len(ofd: u32) -> usize { with(ofd, |s| s.q.front().map_or(0, |p| p.data.len())).unwrap_or(0) }

// ── taps ─────────────────────────────────────────────────────────────────────

/// The protocol a frame is offered under (`eth_type_trans`): 802.3 frames have a length where the ethertype is.
fn ethertype(ll: &[u8], net: &[u8]) -> u16 {
    let t = if ll.len() >= 14 { u16::from_be_bytes([ll[12], ll[13]]) } else { 0 };
    if t >= 0x600 { t } else if net.starts_with(&[0xff, 0xff]) { 1 } else { 4 }
}

/// Interface `at` received (or sends: `out`) `frame`. Call it only if [`on`].
pub(crate) fn tap(at: &At, frame: &[u8], out: bool) { tap_from(at, frame, out, 0) }

/// `skip`: the socket that sends it.
fn tap_from(at: &At, frame: &[u8], out: bool, skip: u32) {
    if frame.len() < 14 { return; }
    let (ll, net) = frame.split_at(14);
    let proto = ethertype(ll, net);
    if at.hat == Hat::None && proto != 0x0800 && proto != 0x86dd { return; } // ARP that the device answers for itself
    let pkttype = if out { OUTGOING } else if at.hat != Hat::Ether || ll[..6] == at.mac { HOST }
        else if ll[..6] == [0xff; 6] { BROADCAST } else if ll[0] & 1 != 0 { MULTICAST } else { OTHERHOST };
    let ll = if at.hat == Hat::None { &[][..] } else { ll };
    let mut ts = 0;
    let mut hit = false;
    for k in list_of(at.ns).lock().iter() {
        if k.ns.id() != at.ns || k.ofd == skip { continue; }
        let mut s = k.s.lock();
        let s = &mut *s;
        if s.ifindex != 0 && s.ifindex != at.ifindex { continue; }
        // One protocol: received frames only, and those of a bridge port belong to the bridge.
        if s.proto != ETH_P_ALL && (out || at.port || s.proto != proto) || out && s.ignore_outgoing { continue; }
        let l2 = if s.raw { ll } else { &[][..] };
        let mut keep = l2.len() + net.len();
        if let Some(f) = s.filter.as_ref() {
            let pkt = sockfilter::Packet {
                ll, net, from_ll: s.raw, protocol: proto, pkttype, ifindex: at.ifindex, hatype: at.hat.arphrd(),
                cpu: unsafe { sched::cpu_id() } as u32, random: sched::monotonic_ns() as u32 ^ (s.gen as u32).wrapping_mul(0x9e37_79b9),
            };
            keep = keep.min(sockfilter::run(&f.code, &pkt) as usize);
            if keep == 0 { continue; }
        }
        let mut src = [0u8; 6];
        if !ll.is_empty() { src.copy_from_slice(&ll[6..12]); }
        let halen = if ll.is_empty() { 0 } else { 6 };
        if ts == 0 { ts = sched::realtime_ns(); }
        if let Some(r) = s.ring.as_mut() {
            let sll = sll(proto, at.ifindex, at.hat.arphrd(), pkttype, halen, src);
            let wake = match r.put(&pktring::Frame { l2, net, keep, status: status(at.hat.arphrd()), ts, sll }, s.drops != 0) {
                Put::Stored { wake } => { s.packets = s.packets.wrapping_add(1); wake }
                Put::Full { wake } => { s.drops = s.drops.wrapping_add(1); wake }
            };
            if wake { s.gen += 1; s.moved = true; hit = true; }
            continue;
        }
        let mut data = Vec::new();
        if s.bytes >= s.limit || data.try_reserve_exact(keep).is_err() || s.q.try_reserve(1).is_err() {
            s.drops = s.drops.wrapping_add(1);
            continue;
        }
        let k = keep.min(l2.len());
        data.extend_from_slice(&l2[..k]);
        data.extend_from_slice(&net[..keep - k]);
        s.bytes += keep + OVERHEAD;
        s.packets = s.packets.wrapping_add(1);
        s.q.push_back(Pkt { data, wire: (l2.len() + net.len()) as u32, net: k as u16, proto, ifindex: at.ifindex, hatype: at.hat.arphrd(),
                            pkttype, halen, src, ts });
        s.gen += 1;
        s.moved = true;
        hit = true;
    }
    if hit { drivers::netdev::kick(); }
}

/// A frame on the loopback device of `ns`: Linux shows it leaving and then arriving. Its stack resolves
/// neighbours like an Ethernet one, which on Linux it doesn't: those frames are not shown.
pub(crate) fn tap_lo(ns: u16, frame: &[u8]) {
    if frame.len() < 14 { return; }
    match u16::from_be_bytes([frame[12], frame[13]]) {
        0x0800 => {}
        0x86dd if !(frame.len() > 54 && frame[20] == 58 && (133..=137).contains(&frame[54])) => {}
        _ => return,
    }
    tap_lo_from(ns, frame, 0);
}

fn tap_lo_from(ns: u16, frame: &[u8], skip: u32) {
    let at = At { ns, ifindex: 1, hat: Hat::Loopback, mac: [0; 6], port: false };
    // The addresses the stack uses for itself are not part of the frame, which would need a copy: hide them.
    let mut f = Vec::new();
    if f.try_reserve_exact(frame.len()).is_err() { return; }
    f.extend_from_slice(&[0; 12]);
    f.extend_from_slice(&frame[12..]);
    tap_from(&at, &f, true, skip);
    tap_from(&at, &f, false, 0);
}

/// [`tap`] for a frame of NIC `nif`.
pub(crate) fn tap_nic(nif: &drivers::netdev::Netif, frame: &[u8], out: bool) {
    tap(&At { ns: 0, ifindex: nif.ifindex(), hat: Hat::Ether, mac: nif.mac().unwrap_or([0; 6]), port: false }, frame, out);
}

// ── the daemon's part ────────────────────────────────────────────────────────

/// One look at every socket: wake whoever got packets, close the ring blocks whose time is over, and tell bound
/// sockets when their interface goes down or away. A frame that comes to one already looked at makes another pass. No
/// lock held.
pub(crate) fn daemon_pass() {
    let now = sched::monotonic_ns();
    pktring::reap(now);
    let mut due = u64::MAX;
    if OPEN.load(Ordering::Acquire) != 0 {
        // Many are bound to the same interface: what the last one's was.
        let mut seen = (0, 0, None);
        let mut at = 0;
        while let Some(k) = after(at) {
            at = k.ofd;
            let (ifindex, was_up) = { let s = k.s.lock(); (s.ifindex, s.up) };
            let mut state = Some(was_up);
            if ifindex != 0 && ifindex != GONE {
                let ns = k.ns.id();
                if (seen.0, seen.1) != (ns, ifindex) { seen = (ns, ifindex, dev(ns, ifindex).map(|d| d.up)); }
                state = seen.2;
            }
            let wake = {
                let mut s = k.s.lock();
                if state != Some(was_up) && s.ifindex == ifindex {
                    if state.is_none() { s.ifindex = GONE; }
                    s.up = state == Some(true);
                    if was_up && !s.up { s.err = 100; s.gen += 1; s.moved = true; }
                }
                let losing = s.drops != 0;
                if s.ring.as_mut().is_some_and(|r| r.expire(now, losing)) { s.gen += 1; s.moved = true; }
                if let Some(d) = s.ring.as_ref().and_then(|r| r.due()) { due = due.min(d); }
                core::mem::take(&mut s.moved)
            };
            if wake { sched::wake_poll_key(sock_state_key(at)); }
        }
    }
    DUE.store(due, Ordering::Relaxed);
}

/// Nanoseconds until the daemon has something to do here.
pub(crate) fn next_due(now: u64) -> Option<u64> {
    let d = DUE.load(Ordering::Relaxed).min(pktring::next_reap());
    (d != u64::MAX).then(|| d.saturating_sub(now))
}

/// Let `f` wait for NIC `id`; false: no room.
pub(crate) fn send_nic(id: u8, f: Vec<u8>) -> bool {
    let mut q = TXQ.lock();
    if q.len() >= TXQ_CAP || q.try_reserve(1).is_err() { return false; }
    q.push_back((id, f));
    TXQ_N.store(q.len(), Ordering::Release);
    drop(q);
    drivers::netdev::kick();
    true
}

/// Give the frames that wait for `nif` to it; while it is down they are dropped.
pub(crate) fn drain_tx(nif: &drivers::netdev::Netif, down: bool) {
    if TXQ_N.load(Ordering::Acquire) == 0 { return; }
    while down || nif.tx_ready() {
        let f = {
            let mut q = TXQ.lock();
            let Some(i) = q.iter().position(|x| x.0 == nif.id) else { return };
            let f = q.remove(i);
            TXQ_N.store(q.len(), Ordering::Release);
            f
        };
        let Some((_, f)) = f else { return };
        let st = &iface::STATS[nif.id as usize];
        if !down && nif.send(&f) { st.tx(f.len()); LAST_TRAFFIC_NS.store(sched::monotonic_ns(), Ordering::Relaxed); }
        else { st.tx_drop.fetch_add(1, Ordering::Relaxed); }
    }
}

// ── interfaces ───────────────────────────────────────────────────────────────

enum Dev { Lo, Nic(u8), Vif(Sid) }
struct DevInfo { dev: Dev, at: At, up: bool, mtu: usize }

/// Interface `ifindex` of namespace `ns`.
fn dev(ns: u16, ifindex: u32) -> Option<DevInfo> {
    let at = |hat, mac| At { ns, ifindex, hat, mac, port: false };
    if ifindex == 1 {
        return Some(DevInfo { dev: Dev::Lo, at: at(Hat::Loopback, [0; 6]), up: ns == 0 || sched::ns::lo_admin_up(ns), mtu: 65536 });
    }
    if ns == 0 {
        if let Some(n) = drivers::netdev::iter().find(|n| n.ifindex() == ifindex) {
            return Some(DevInfo { dev: Dev::Nic(n.id), at: at(Hat::Ether, n.mac().unwrap_or([0; 6])), up: !iface::admin_down(n.id), mtu: 1500 });
        }
    }
    let v = vif::VIFS.lock();
    let (i, x) = v.iter().enumerate().find_map(|(i, x)| x.as_ref().filter(|x| x.netns == ns && x.ifindex == ifindex).map(|x| (i, x)))?;
    Some(DevInfo { dev: Dev::Vif(i as Sid), at: at(tunbe::hat(x.kind), x.mac), up: x.admin_up, mtu: x.mtu as usize })
}

// ── system calls ─────────────────────────────────────────────────────────────

/// A `sockaddr_ll` from the caller.
struct Sll { proto: u16, ifindex: u32, halen: u8, addr: [u8; 8] }

fn read_sll(ptr: usize, len: usize) -> Result<Sll, i32> {
    if len < SLL_LEN { return Err(-22); }
    let mut b = [0u8; SLL_LEN];
    if !ucopy_in(&mut b, ptr) { return Err(-14); }
    if u16::from_ne_bytes([b[0], b[1]]) as usize != AF_PACKET { return Err(-22); }
    Ok(Sll { proto: u16::from_be_bytes([b[2], b[3]]), ifindex: u32::from_ne_bytes([b[4], b[5], b[6], b[7]]), halen: b[11], addr: b[12..20].try_into().unwrap() })
}

fn sll(proto: u16, ifindex: u32, hatype: u16, pkttype: u8, halen: u8, addr: [u8; 6]) -> [u8; SLL_LEN] {
    let mut b = [0u8; SLL_LEN];
    b[0..2].copy_from_slice(&(AF_PACKET as u16).to_ne_bytes());
    b[2..4].copy_from_slice(&proto.to_be_bytes());
    b[4..8].copy_from_slice(&ifindex.to_ne_bytes());
    b[8..10].copy_from_slice(&hatype.to_ne_bytes());
    b[10] = pkttype;
    b[11] = halen;
    b[12..18].copy_from_slice(&addr);
    b
}

pub(crate) fn bind(ofd: u32, addr_ptr: usize, addrlen: usize) -> Message {
    let a = match read_sll(addr_ptr, addrlen) { Ok(a) => a, Err(e) => return err_reply(e) };
    let Some(k) = find(ofd) else { return err_reply(-9) };
    let ns = k.ns.id();
    let up = if a.ifindex == 0 { true } else {
        match dev(ns, a.ifindex) { Some(d) => d.up, None => return err_reply(-19) } // ENODEV
    };
    // Bound before it is offered a first frame.
    let old = {
        let mut s = k.s.lock();
        let old = (s.proto, s.ifindex, s.up);
        if a.proto != 0 { s.proto = a.proto; }
        s.ifindex = a.ifindex;
        s.up = up;
        old
    };
    let listed = a.proto == 0 || list(&k.0);
    let mut s = k.s.lock();
    if !listed {
        (s.proto, s.ifindex, s.up) = old;
        return err_reply(-12);
    }
    // As on Linux, binding to an interface that is down works, and the next call hears of it.
    if !up { s.err = 100; s.gen += 1; }
    drop(s);
    if !up { sched::wake_poll_key(sock_state_key(ofd)); }
    ok_reply()
}

pub(crate) fn getsockname(ofd: u32, addr_ptr: usize, addrlen_ptr: usize) -> Message {
    let Some((ns, proto, ifindex)) = with(ofd, |s| (s.ns, s.proto, s.ifindex)) else { return err_reply(-9) };
    let Some(cap) = read_user::<i32>(addrlen_ptr) else { return err_reply(-14) };
    if cap < 0 { return err_reply(-22); }
    let d = if ifindex == 0 { None } else { dev(ns, ifindex) };
    let (hat, halen, mac) = d.map_or((0, 0, [0; 6]), |d| (d.at.hat.arphrd(), if d.at.hat == Hat::None { 0 } else { 6 }, d.at.mac));
    let b = sll(proto, ifindex, hat, 0, halen, mac);
    let n = 12 + halen as usize;
    if !ucopy_out(addr_ptr, &b[..n.min(cap as usize)]) || !wr_user(addrlen_ptr, n as u32) { return err_reply(-14); }
    ok_reply()
}

/// Send `data` as socket `ofd`; `addr`: the caller's (pointer, length), if any.
fn send(ofd: u32, data: Vec<u8>, addr: Option<(usize, usize)>) -> Message {
    let to = match addr.map(|(p, l)| read_sll(p, l)) { Some(Ok(a)) => Some(a), Some(Err(e)) => return err_reply(e), None => None };
    let Some((ns, raw, sproto, bound, err)) = with(ofd, |s| (s.ns, s.raw, s.proto, s.ifindex, core::mem::take(&mut s.err))) else { return err_reply(-9) };
    if err != 0 { return err_reply(-err); }
    let (proto, ifindex) = to.as_ref().map_or((sproto, bound), |a| (a.proto, a.ifindex));
    let Some(d) = dev(ns, ifindex) else { return err_reply(-6) }; // ENXIO
    if !d.up { return err_reply(-100); } // ENETDOWN
    let len = data.len();
    let hlen = if d.at.hat == Hat::None { 0 } else { 14 };
    if len > d.mtu + if raw { hlen } else { 0 } { return err_reply(-90); } // EMSGSIZE
    // Every frame has an Ethernet header in here, that of a tun device just isn't shown.
    let frame = if raw && hlen != 0 {
        if len < hlen { return err_reply(-22); }
        data
    } else {
        let mut dst = [0u8; 6];
        if hlen != 0 {
            // The destination is the address's; without one there is no header to build.
            match &to { Some(a) if a.halen >= 6 => dst.copy_from_slice(&a.addr[..6]), _ => return err_reply(-22) }
        }
        let proto = if proto != 0 || hlen != 0 { proto } else if data.first().is_some_and(|b| b >> 4 == 6) { 0x86dd } else { 0x0800 };
        let mut f = Vec::new();
        if f.try_reserve_exact(14 + len).is_err() { return err_reply(-105); }
        f.extend_from_slice(&dst);
        f.extend_from_slice(&d.at.mac);
        f.extend_from_slice(&proto.to_be_bytes());
        f.extend_from_slice(&data);
        f
    };
    let r = match d.dev {
        Dev::Lo => { if on(ns) { tap_lo_from(ns, &frame, ofd); } lo_receive(ns, frame) }
        Dev::Nic(id) => {
            {
                let mut q = TXQ.lock();
                if q.len() >= TXQ_CAP || q.try_reserve(1).is_err() { return err_reply(-105); } // ENOBUFS
                // Shown to the other sockets before the daemon can get an answer to it.
                if on(ns) { tap_from(&d.at, &frame, true, ofd); }
                q.push_back((id, frame));
                TXQ_N.store(q.len(), Ordering::Release);
            }
            drivers::netdev::kick();
            Ok(())
        }
        Dev::Vif(sid) => { if on(ns) { tap_from(&d.at, &frame, true, ofd); } tunbe::xmit(sid, ns, ifindex, frame) }
    };
    match r { Ok(()) => val_reply(len as u64), Err(Xmit::Full) => err_reply(-105), Err(Xmit::Gone) => err_reply(-6) }
}

/// Queue `frame` on the loopback device of `ns`, addressed to its stack.
fn lo_receive(ns: u16, mut frame: Vec<u8>) -> Result<(), Xmit> {
    // The address of `make_loopback_stack`.
    const LO_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
    frame[..6].copy_from_slice(&LO_MAC);
    frame[6..12].copy_from_slice(&LO_MAC);
    let Some(sid) = (if ns == 0 { Some(LO) } else { vif::lo_up_sid(ns) }) else { return Err(Xmit::Gone) };
    // The stack's own frames are not limited here: TCP windows and socket buffers are. The number may be another
    // namespace's stack by now.
    match stack_for(sid).as_mut().and_then(|s| s.loopback_dev.as_mut()).filter(|d| d.ns() == ns) {
        Some(d) if d.queued() >= LOQ_CAP => return Err(Xmit::Full),
        Some(d) => d.push(frame),
        None => return Err(Xmit::Gone),
    }
    drivers::netdev::kick();
    Ok(())
}

/// The longest message there can be a frame for.
const MAX_SEND: usize = 65536 + 14;

pub(crate) fn send_buf(ofd: u32, buf_ptr: usize, len: usize, addr_ptr: usize, addrlen: usize) -> Message {
    if len > MAX_SEND { return err_reply(-90); }
    let Some(mut data) = try_zeroed_vec(len) else { return err_reply(-105) };
    // A kernel buffer when sendfile or splice calls; the system call checked a user one.
    if !dcopy_in(&mut data, buf_ptr) { return err_reply(-14); }
    send(ofd, data, if addr_ptr != 0 { Some((addr_ptr, addrlen)) } else { None })
}

/// The iovecs of a message: `(pointer, length)` pairs in user memory.
fn iov(iov_ptr: usize, i: usize) -> Result<(usize, usize), i32> { Ok((rd_usize(iov_ptr + i * 16)?, rd_usize(iov_ptr + i * 16 + 8)?)) }

/// `syn`: (iov pointer, count) of a writev, which has no msghdr.
pub(crate) fn send_msg(ofd: u32, msghdr_ptr: usize, syn: Option<(usize, usize)>) -> Message {
    let run = || -> Result<Message, i32> {
        let (name, nlen, iov_ptr, cnt) = match syn {
            Some((p, c)) => (0, 0, p, c),
            None => (rd_usize(msghdr_ptr)?, read_user::<u32>(msghdr_ptr + 8).ok_or(-14)? as usize, rd_usize(msghdr_ptr + 16)?, rd_usize(msghdr_ptr + 24)?),
        };
        if cnt > UIO_MAXIOV { return Err(-90); }
        let mut data: Vec<u8> = Vec::new();
        for i in 0..cnt {
            let (b, l) = iov(iov_ptr, i)?;
            if l > MAX_SEND - data.len() { return Err(-90); }
            let at = data.len();
            data.try_reserve(l).map_err(|_| -105)?;
            data.resize(at + l, 0);
            if l != 0 && !ucopy_in(&mut data[at..], b) { return Err(-14); }
        }
        Ok(send(ofd, data, if name != 0 { Some((name, nlen)) } else { None }))
    };
    run().unwrap_or_else(err_reply)
}

/// The next packet (a copy with `peek`).
fn next(ofd: u32, peek: bool) -> Result<Pkt, i32> {
    with(ofd, |s| {
        if s.err != 0 { return Err(-core::mem::take(&mut s.err)); }
        if peek {
            let p = s.q.front().ok_or(-11)?;
            let mut data = Vec::new();
            data.try_reserve_exact(p.data.len()).map_err(|_| -105)?;
            data.extend_from_slice(&p.data);
            return Ok(Pkt { data, ..*p });
        }
        let p = s.q.pop_front().ok_or(-11)?;
        s.bytes -= p.data.len() + OVERHEAD;
        Ok(p)
    }).unwrap_or(Err(-9))
}

/// Store the sender of `p` at `ptr`, whose room and length are at `len_ptr`.
fn put_name(p: &Pkt, ptr: usize, len_ptr: usize) -> Result<(), i32> {
    let cap = read_user::<i32>(len_ptr).ok_or(-14)?;
    if cap < 0 { return Err(-22); }
    let b = sll(p.proto, p.ifindex, p.hatype, p.pkttype, p.halen, p.src);
    if !ucopy_out(ptr, &b[..SLL_LEN.min(cap as usize)]) || !wr_user(len_ptr, SLL_LEN as u32) { return Err(-14); }
    Ok(())
}

pub(crate) fn recv(ofd: u32, buf_ptr: usize, len: usize, addr_ptr: usize, addrlen_ptr: usize, flags: usize) -> Message {
    if flags & MSG_ERRQUEUE != 0 { return err_reply(-11); }
    let p = match next(ofd, flags & MSG_PEEK != 0) { Ok(p) => p, Err(e) => return err_reply(e) };
    let n = p.data.len().min(len);
    if n > 0 && !dcopy_out(buf_ptr, &p.data[..n]) { return err_reply(-14); }
    if addr_ptr != 0 { if let Err(e) = put_name(&p, addr_ptr, addrlen_ptr) { return err_reply(e); } }
    val_reply(if flags & MSG_TRUNC as usize != 0 { p.data.len() } else { n } as u64)
}

pub(crate) fn recv_msg(ofd: u32, msghdr_ptr: usize, flags: usize, syn: Option<(usize, usize)>) -> Message {
    if flags & MSG_ERRQUEUE != 0 { return err_reply(-11); }
    let run = || -> Result<usize, i32> {
        let (name, iov_ptr, cnt, ctl, room) = match syn {
            Some((p, c)) => (0, p, c, 0, 0),
            None => (rd_usize(msghdr_ptr)?, rd_usize(msghdr_ptr + 16)?, rd_usize(msghdr_ptr + 24)?, rd_usize(msghdr_ptr + 32)?, rd_usize(msghdr_ptr + 40)?),
        };
        if cnt > UIO_MAXIOV { return Err(-90); }
        let p = next(ofd, flags & MSG_PEEK != 0)?;
        let mut off = 0;
        for i in 0..cnt {
            if off >= p.data.len() { break; }
            let (b, l) = iov(iov_ptr, i)?;
            let k = l.min(p.data.len() - off);
            if k > 0 && !ucopy_out(b, &p.data[off..off + k]) { return Err(-14); }
            off += k;
        }
        if name != 0 { put_name(&p, name, msghdr_ptr + 8)?; }
        let (aux, stamp) = with(ofd, |s| (s.auxdata, s.stamp)).unwrap_or((false, 0));
        let mut c = Control { ptr: ctl, room: if ctl == 0 { 0 } else { room }, used: 0, cut: false };
        if stamp != 0 {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&(p.ts / 1_000_000_000).to_ne_bytes());
            let sub = p.ts % 1_000_000_000;
            b[8..].copy_from_slice(&(if stamp == 1 { sub / 1000 } else { sub }).to_ne_bytes());
            c.put(SOL_SOCKET as u32, if stamp == 1 { SO_TIMESTAMP } else { SO_TIMESTAMPNS } as u32, &b)?;
        }
        if aux {
            // struct tpacket_auxdata: status, len, snaplen, mac, net, vlan_tci, vlan_tpid. A VLAN tag stays in the frame.
            let mut b = [0u8; 20];
            b[0..4].copy_from_slice(&status(p.hatype).to_ne_bytes());
            b[4..8].copy_from_slice(&p.wire.to_ne_bytes());
            b[8..12].copy_from_slice(&(p.data.len() as u32).to_ne_bytes());
            b[14..16].copy_from_slice(&p.net.to_ne_bytes());
            c.put(SOL_PACKET as u32, PACKET_AUXDATA as u32, &b)?;
        }
        unsafe { write_msg_tail(msghdr_ptr, c.used, if off < p.data.len() { MSG_TRUNC } else { 0 } | if c.cut { MSG_CTRUNC } else { 0 }); }
        Ok(if flags & MSG_TRUNC as usize != 0 { p.data.len() } else { off })
    };
    match run() { Ok(n) => val_reply(n as u64), Err(e) => err_reply(e) }
}

/// tp_status of a packet: for the user (1); the checksums of loopback packets are not filled in (8).
fn status(hatype: u16) -> u32 { 1 | if hatype == ARPHRD_LOOPBACK { 8 } else { 0 } }

/// Control messages for the caller's buffer.
struct Control { ptr: usize, room: usize, used: usize, cut: bool }
impl Control {
    fn put(&mut self, level: u32, ty: u32, d: &[u8]) -> Result<(), i32> {
        let len = 16 + d.len();
        if self.room - self.used < len { self.cut = true; return Ok(()); }
        let mut b = [0u8; 48];
        b[..8].copy_from_slice(&len.to_ne_bytes());
        b[8..12].copy_from_slice(&level.to_ne_bytes());
        b[12..16].copy_from_slice(&ty.to_ne_bytes());
        b[16..len].copy_from_slice(d);
        if !ucopy_out(self.ptr + self.used, &b[..len]) { return Err(-14); }
        self.used = (self.used + ((len + 7) & !7)).min(self.room);
        Ok(())
    }
}

const PACKET_ADD_MEMBERSHIP: usize = 1;
const PACKET_DROP_MEMBERSHIP: usize = 2;
const PACKET_RX_RING: usize = 5;
const PACKET_STATISTICS: usize = 6;
const PACKET_COPY_THRESH: usize = 7;
const PACKET_AUXDATA: usize = 8;
const PACKET_ORIGDEV: usize = 9;
const PACKET_VERSION: usize = 10;
const PACKET_HDRLEN: usize = 11;
const PACKET_RESERVE: usize = 12;
const PACKET_QDISC_BYPASS: usize = 20;
const PACKET_IGNORE_OUTGOING: usize = 23;
const SO_RCVBUF: usize = 8;
const SO_ATTACH_FILTER: usize = 26;
const SO_DETACH_FILTER: usize = 27;
const SO_TIMESTAMP: usize = 29;
const SO_RCVBUFFORCE: usize = 33;
const SO_TIMESTAMPNS: usize = 35;
const SO_PROTOCOL: usize = 38;
const SO_LOCK_FILTER: usize = 44;
const CAP_NET_ADMIN: u32 = 12;

/// `None`: an option every socket has, which the caller handles.
pub(crate) fn setsockopt(ofd: u32, pid: u32, level: usize, name: usize, ptr: usize, len: usize) -> Option<Message> {
    let int = || if len < 4 { Err(-22) } else { read_user::<i32>(ptr).ok_or(-14) };
    let r = if level == SOL_PACKET {
        match name {
            PACKET_ADD_MEMBERSHIP | PACKET_DROP_MEMBERSHIP => membership(ofd, name == PACKET_ADD_MEMBERSHIP, ptr, len),
            PACKET_AUXDATA => int().map(|v| { with(ofd, |s| s.auxdata = v != 0); }),
            PACKET_IGNORE_OUTGOING => int().and_then(|v| if v & !1 != 0 { Err(-22) } else { with(ofd, |s| s.ignore_outgoing = v != 0); Ok(()) }),
            PACKET_RX_RING => {
                // A killed task runs on until every page has an owner.
                sched::ksync::must_finish_begin();
                let r = set_ring(ofd, ptr, len);
                sched::ksync::must_finish_end();
                r
            }
            PACKET_VERSION | PACKET_RESERVE => int().and_then(|v| with(ofd, |s| {
                if v < 0 || name == PACKET_VERSION && v as u32 > pktring::V3 { return Err(-22); }
                if s.ring.is_some() { return Err(-16); } // EBUSY
                if name == PACKET_VERSION { s.version = v as u32; } else { s.reserve = v as u32; }
                Ok(())
            }).unwrap_or(Err(-9))),
            // Without a meaning here: no copy to a second queue, no bonded interfaces, no queueing discipline.
            PACKET_COPY_THRESH | PACKET_ORIGDEV | PACKET_QDISC_BYPASS => int().map(|_| ()),
            _ => Err(-ENOPROTOOPT),
        }
    } else if level == SOL_SOCKET as usize {
        match name {
            SO_ATTACH_FILTER => attach(ofd, ptr, len),
            SO_DETACH_FILTER => {
                let _end = sched::ksync::MustFinish::new();
                let old = with(ofd, |s| if s.filter_locked { Err(-1) } else { Ok(s.filter.take()) });
                // The old one is freed here, after the lock.
                match old { Some(Ok(Some(_))) => Ok(()), Some(Ok(None)) => Err(-2), Some(Err(e)) => Err(e), None => Err(-9) }
            }
            SO_LOCK_FILTER => int().and_then(|v| with(ofd, |s| {
                if s.filter_locked && v == 0 { return Err(-1); }
                s.filter_locked = v != 0;
                Ok(())
            }).unwrap_or(Err(-9))),
            SO_TIMESTAMP | SO_TIMESTAMPNS => int().map(|v| { with(ofd, |s| s.stamp = if v == 0 { 0 } else if name == SO_TIMESTAMP { 1 } else { 2 }); }),
            SO_RCVBUF | SO_RCVBUFFORCE => int().and_then(|v| {
                let force = name == SO_RCVBUFFORCE;
                if force && !sched::caps::ns_capable_in_of(pid, 0, CAP_NET_ADMIN) { return Err(-1); }
                // Linux doubles the value for its own overhead, and has a smallest size.
                let v = (v.max(0) as usize).min(if force { RCVBUF_FORCE_MAX / 2 } else { RCVBUF }) * 2;
                with(ofd, |s| s.limit = v.max(2304));
                Ok(())
            }),
            _ => return None,
        }
    } else { return None };
    Some(match r { Ok(()) => ok_reply(), Err(e) => err_reply(e) })
}

/// `struct sock_fprog { unsigned short len; struct sock_filter *filter; }`
fn attach(ofd: u32, ptr: usize, len: usize) -> Result<(), i32> {
    if len != 16 { return Err(-22); }
    let n = read_user::<u16>(ptr).ok_or(-14)? as usize;
    let at = rd_usize(ptr + 8)?;
    if n == 0 || n > sockfilter::MAX_INSNS { return Err(-22); }
    let mut raw = try_zeroed_vec(n * 8).ok_or(-12)?;
    if !ucopy_in(&mut raw, at) { return Err(-14); }
    let mut p: Vec<Insn> = Vec::new();
    p.try_reserve_exact(n).map_err(|_| -12)?;
    p.extend(raw.chunks_exact(8).map(|c| Insn { code: u16::from_ne_bytes([c[0], c[1]]), jt: c[2], jf: c[3], k: u32::from_ne_bytes([c[4], c[5], c[6], c[7]]) }));
    if !sockfilter::check(&p) { return Err(-22); }
    // A killed task runs on until the filter has a socket or is given back.
    let _end = sched::ksync::MustFinish::new();
    let mut new = Some(Filter::new(p, sched::cred::payer()).ok_or(-12)?);
    // What it replaces is freed after the lock.
    let r = with(ofd, |s| if s.filter_locked { Err(-1) } else { core::mem::swap(&mut s.filter, &mut new); Ok(()) });
    drop(new);
    r.unwrap_or(Err(-9))
}

/// PACKET_RX_RING: a new ring instead of none, or none (no blocks) instead of the present one, unless it is mapped.
fn set_ring(ofd: u32, ptr: usize, len: usize) -> Result<(), i32> {
    let (version, reserve, have, mapped) = with(ofd, |s| (s.version, s.reserve, s.ring.is_some(), s.ring.as_ref().is_some_and(|r| r.mapped()))).ok_or(-9)?;
    let size = if version == pktring::V3 { 28 } else { 16 };
    if len < size { return Err(-22); }
    let mut b = [0u8; 28];
    if !ucopy_in(&mut b[..size], ptr) { return Err(-14); }
    let w = |i: usize| u32::from_ne_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
    let r = pktring::Req { block_size: w(0), block_nr: w(1), frame_size: w(2), frame_nr: w(3), tov: w(4), private: w(5) };
    if mapped || have && r.block_nr != 0 { return Err(-16); }
    let mut new = if r.block_nr != 0 { Some(Ring::new(version, reserve, &r)?) } else if r.frame_nr != 0 { return Err(-22) } else { None };
    let mut q = VecDeque::new();
    // What it replaces is freed after the lock.
    let r = with(ofd, |s| {
        // Another thread may have been here meanwhile.
        if s.version != version || s.reserve != reserve || s.ring.as_ref().is_some_and(|r| new.is_some() || r.mapped()) { return Err(-16); }
        core::mem::swap(&mut s.ring, &mut new);
        core::mem::swap(&mut s.q, &mut q);
        s.bytes = 0;
        Ok(())
    });
    drop((new, q));
    r.unwrap_or(Err(-9))
}

/// mmap of socket `fd` of `pid`: the pages of its ring, each with a reference for the mapping. `None`: no packet socket.
pub fn mmap(pid: u32, fd: usize, off: usize, len: usize) -> Option<Result<Vec<usize>, isize>> {
    let ofd = of(pid, fd)?;
    with(ofd, |s| match &s.ring { Some(r) if off == 0 => r.pin(len), _ => Err(-22) })
}

/// `struct packet_mreq { int ifindex; unsigned short type, alen; unsigned char address[8]; }`. The interfaces take
/// every multicast frame already, and none has a promiscuous mode to switch on: a membership is only kept.
fn membership(ofd: u32, add: bool, ptr: usize, len: usize) -> Result<(), i32> {
    if len < 16 { return Err(-22); }
    let mut b = [0u8; 16];
    if !ucopy_in(&mut b, ptr) { return Err(-14); }
    let ifindex = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    let (ty, alen) = (u16::from_ne_bytes([b[4], b[5]]), u16::from_ne_bytes([b[6], b[7]]));
    let addr: [u8; 8] = b[8..16].try_into().unwrap();
    let ns = with(ofd, |s| s.ns).ok_or(-9)?;
    if add {
        if dev(ns, ifindex).is_none() { return Err(-19); }
        if alen > 6 || ty > 3 { return Err(-22); }
    }
    with(ofd, |s| {
        let a = alen.min(8) as usize;
        let at = s.members.iter().position(|m| m.ifindex == ifindex && m.ty == ty && m.alen == alen && m.addr[..a] == addr[..a]);
        match (add, at) {
            (true, Some(i)) => s.members[i].n = s.members[i].n.saturating_add(1),
            (true, None) => {
                if s.members.len() >= MEMBERSHIPS_MAX || s.members.try_reserve(1).is_err() { return Err(-105); }
                s.members.push(Member { ifindex, ty, addr, alen, n: 1 });
            }
            (false, Some(i)) => { s.members[i].n -= 1; if s.members[i].n == 0 { s.members.swap_remove(i); } }
            (false, None) => {} // as on Linux
        }
        Ok(())
    }).unwrap_or(Err(-9))
}

/// `None`: an option every socket has, which the caller handles.
pub(crate) fn getsockopt(ofd: u32, level: usize, name: usize, ptr: usize, len_ptr: usize) -> Option<Message> {
    let int = |v: Option<u32>| v.map(|v| ([v, 0, 0], 4)).ok_or(-9);
    let r: Result<([u32; 3], usize), i32> = if level == SOL_PACKET {
        match name {
            // Reading them clears them. The packets include the dropped ones. V3 also counts how often the ring stood still.
            PACKET_STATISTICS => with(ofd, |s| {
                let r = [s.packets.wrapping_add(s.drops), s.drops, s.ring.as_mut().map_or(0, |r| r.take_freezes())];
                s.packets = 0; s.drops = 0;
                (r, if s.version == pktring::V3 { 12 } else { 8 })
            }).ok_or(-9),
            PACKET_VERSION => int(with(ofd, |s| s.version)),
            PACKET_RESERVE => int(with(ofd, |s| s.reserve)),
            // Asked with a version in the buffer.
            PACKET_HDRLEN => match (read_user::<i32>(len_ptr), read_user::<u32>(ptr)) {
                (Some(l), _) if l < 4 => Err(-22),
                (Some(_), Some(v)) => pktring::header_len(v).map(|n| ([n, 0, 0], 4)).ok_or(-22),
                _ => Err(-14),
            },
            PACKET_AUXDATA => int(with(ofd, |s| s.auxdata as u32)),
            PACKET_IGNORE_OUTGOING => int(with(ofd, |s| s.ignore_outgoing as u32)),
            PACKET_ORIGDEV | PACKET_QDISC_BYPASS => int(Some(0)),
            _ => Err(-ENOPROTOOPT),
        }
    } else if level == SOL_SOCKET as usize {
        match name {
            SO_ERROR => int(with(ofd, |s| core::mem::take(&mut s.err) as u32)),
            SO_RCVBUF => int(with(ofd, |s| s.limit as u32)),
            SO_PROTOCOL => int(Some(0)), // as on Linux: the protocol is part of the address
            SO_LOCK_FILTER => int(with(ofd, |s| s.filter_locked as u32)),
            SO_TIMESTAMP => int(with(ofd, |s| (s.stamp == 1) as u32)),
            SO_TIMESTAMPNS => int(with(ofd, |s| (s.stamp == 2) as u32)),
            _ => return None,
        }
    } else { return None };
    let r = r.and_then(|(v, size)| {
        let cap = read_user::<i32>(len_ptr).ok_or(-14)?;
        if cap < 0 { return Err(-22); }
        let mut b = [0u8; 12];
        for (d, v) in b.chunks_exact_mut(4).zip(v) { d.copy_from_slice(&v.to_ne_bytes()); }
        let n = size.min(cap as usize);
        if !ucopy_out(ptr, &b[..n]) || !wr_user(len_ptr, n as u32) { return Err(-14); }
        Ok(())
    });
    Some(match r { Ok(()) => ok_reply(), Err(e) => err_reply(e) })
}

/// /proc/net/packet of namespace `ns`.
pub(crate) fn proc_packet(w: &mut dyn core::fmt::Write, ns: u16) {
    let _ = w.write_str("sk               RefCnt Type Proto  Iface R Rmem   User   Inode\n");
    let mut at = 0;
    while let Some(k) = after(at) {
        at = k.ofd;
        if k.ns.id() != ns { continue; }
        let (ofd, uid) = (k.ofd, k.uid);
        let (ty, proto, ifindex, up, bytes) = { let s = k.s.lock(); (if s.raw { SOCK_RAW } else { SOCK_DGRAM }, s.proto, s.ifindex as i32, s.up, s.bytes) };
        let _ = writeln!(w, "0000000000000000 {:<6} {:<4} {:04x}   {:<5} {:1} {:<6} {:<6} {:<6}", 3, ty, proto, ifindex,
                         (proto != 0 && up) as u8, bytes, uid, ofd);
    }
}
