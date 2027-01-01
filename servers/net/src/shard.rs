//! Netns-0 loopback shards (lane loshardB, design `loshard.md`).
//!
//! One `Interface` + `SocketSet` is one lock, and every loopback TCP pair in netns 0 used to share
//! it. With `/proc/sys/net/core/loshard` = K > 0 (4 by default) a `connect()` to a registered loopback listener,
//! made while `LO` has another busy connection, picks one of K extra loopback stacks (sids
//! `SHARD_BASE + k`), puts a copy of that listener on it and creates the client socket there: the
//! SYN, SYN-ACK and the accepted child never leave the shard's `LoopDev`, so each pair contends only
//! with itself. Nothing ever migrates: a connection that was idle on `LO` and turns busy shares `LO`.
//! K = 0 means every pair is born on `LO`. Shards are built when first picked and never
//! freed; lowering K only stops new placements.

use super::*;
use core::sync::atomic::AtomicU32;
use parkdue::StackDue;

/// Bit k: shard k is built (its `STACKS` slot holds a stack).
static BUILT: AtomicU32 = AtomicU32::new(0);
static BUILD: Mutex<()> = Mutex::new(());
/// TCP sockets per shard: +1 at placement, refreshed after each daemon poll.
pub(crate) static SHARD_LOAD: [AtomicU32; iface::MAX_STACKS - iface::SHARD_BASE] =
    [const { AtomicU32::new(0) }; iface::MAX_STACKS - iface::SHARD_BASE];
static RR: AtomicU32 = AtomicU32::new(0);

/// The shard count in force (0 = off).
pub(crate) fn k() -> usize { (sched::ns::loshard() as usize).min(iface::MAX_STACKS - iface::SHARD_BASE) }

#[inline]
pub(crate) fn sid_of(k: usize) -> Sid { (iface::SHARD_BASE + k) as Sid }

/// True once any shard was built (before that no shard state needs a look).
#[inline]
pub(crate) fn any_built() -> bool { BUILT.load(Ordering::Acquire) != 0 }

/// The shards built so far.
pub(crate) fn built_sids() -> impl Iterator<Item = Sid> {
    let m = BUILT.load(Ordering::Acquire);
    (0..iface::MAX_STACKS - iface::SHARD_BASE).filter(move |i| m >> i & 1 != 0).map(sid_of)
}

/// The next timer of each shard, for the daemon to read without the shard's lock.
static SHARD_DUE: [StackDue; iface::MAX_STACKS - iface::SHARD_BASE] =
    [const { StackDue::new() }; iface::MAX_STACKS - iface::SHARD_BASE];

/// A timer as `poll_delay` gives it, as monotonic ns; `u64::MAX` for none.
pub(crate) fn due_ns(d: Option<smoltcp::time::Duration>) -> u64 {
    d.map_or(u64::MAX, |d| sched::monotonic_ns().saturating_add(d.total_micros() * 1000))
}

/// The record of shard `sid`; `None` for any other stack.
pub(crate) fn due_of(sid: Sid) -> Option<&'static StackDue> {
    (sid as usize).checked_sub(iface::SHARD_BASE).map(|i| &SHARD_DUE[i])
}

/// A shard that holds no socket and may get no new one (switched off): nothing to poll.
pub(crate) fn idle(sid: Sid) -> bool {
    let Some(i) = (sid as usize).checked_sub(iface::SHARD_BASE) else { return false };
    // The order matters: a `Hold` raises the load before it goes.
    k() == 0 && PENDING[1 + i].load(Ordering::Acquire) == 0 && SHARD_LOAD[i].load(Ordering::Relaxed) == 0
}

/// True for a shard with no timer due, no socket to look at and no frame queued: a daemon pass need
/// not poll it. A pass polls every built shard otherwise, under the lock its pairs run on, for
/// traffic that is none of its business.
pub(crate) fn settled(s: &mut NetStack, sid: Sid) -> bool {
    if (sid as usize) < iface::SHARD_BASE || s.loopback_dev.as_ref().map_or(true, |d| d.queued() != 0) { return false; }
    apply_tcp_limits(s);
    s.interface.poll_delay(stack_now(), &s.socket_set).map_or(true, |d| d.total_micros() > 0)
}

/// How many TCP sockets with large buffers there are, of `TCP_BIG_SOCKETS` at most: `LO` and the shards count together, so that
/// shards take no more memory than `LO` alone, and every other stack for itself.
pub(crate) fn big_of(sid: Sid) -> &'static core::sync::atomic::AtomicUsize {
    static BIG: [core::sync::atomic::AtomicUsize; iface::MAX_STACKS] = [const { core::sync::atomic::AtomicUsize::new(0) }; iface::MAX_STACKS];
    &BIG[if sid as usize >= iface::SHARD_BASE { LO } else { sid } as usize]
}

/// Record the TCP socket count of shard `sid` after a poll.
pub(crate) fn refresh(sid: Sid, set: &SocketSet<'static>) {
    let Some(i) = (sid as usize).checked_sub(iface::SHARD_BASE) else { return };
    let n = set.iter().filter(|(_, sk)| matches!(sk, smoltcp::socket::Socket::Tcp(_))).count();
    SHARD_LOAD[i].store(n as u32, Ordering::Relaxed);
}

/// Build shard `k` if it is not yet. False when it could not be.
fn ensure(k: usize) -> bool {
    if BUILT.load(Ordering::Acquire) >> k & 1 != 0 { return true; }
    let _g = BUILD.lock();
    if BUILT.load(Ordering::Acquire) >> k & 1 != 0 { return true; }
    let mut st = make_loopback_stack();
    st.interface.set_pmtu_scope(LO as u16);
    bump_stack_gen();
    *stack_for(sid_of(k)) = Some(st);
    bump_stack_gen();
    BUILT.fetch_or(1 << k, Ordering::Release);
    true
}

/// Connects that chose `LO` (0) or shard k (1 + k) and have not put their socket there yet.
static PENDING: [AtomicU32; 1 + iface::MAX_STACKS - iface::SHARD_BASE] = [const { AtomicU32::new(0) }; 1 + iface::MAX_STACKS - iface::SHARD_BASE];

/// One connect counted in `PENDING`, until dropped. A shard's poll may have stored a load of 0 before the
/// socket was added, and with the switch off nothing would poll it again: the SYN would stay unsent.
pub(crate) struct Hold(usize);
impl Hold {
    fn take(i: usize) -> Hold { PENDING[i].fetch_add(1, Ordering::Relaxed); Hold(i) }
}
impl Drop for Hold {
    fn drop(&mut self) {
        // One too many if the connect failed: the poll it allows corrects that.
        if let Some(k) = self.0.checked_sub(1) { SHARD_LOAD[k].fetch_max(1, Ordering::Relaxed); }
        PENDING[self.0].fetch_sub(1, Ordering::Release);
    }
}

/// A connection on `LO` that heard nothing from its peer for this long is not busy.
const LO_BUSY_MS: i64 = 5000;

/// (busy, open) TCP sockets of `LO`; a connection has two. A socket that sent nothing yet is busy:
/// a program that opens several connections and then uses them wants them apart.
/// An end in FIN_WAIT does not count: while data still comes to it its peer in CLOSE_WAIT does, and with both ends
/// closed the connection is over, though the next connect may come before its last segments.
fn lo_use(set: &SocketSet<'static>, now: Instant) -> (usize, usize) {
    use tcp::State::*;
    let (mut busy, mut open) = (0, 0);
    for (_, sk) in set.iter() {
        let smoltcp::socket::Socket::Tcp(t) = sk else { continue };
        if !matches!(t.state(), SynSent | SynReceived | Established | CloseWait) { continue; }
        open += 1;
        if t.last_heard().map_or(true, |h| now.total_millis() - h.total_millis() < LO_BUSY_MS) { busy += 1; }
    }
    (busy, open)
}

/// Take `LO` for one more connection if nothing there would share its lock: no busy connection and
/// no other connect on its way. Idle connections may turn busy later, so `LO` does not collect them:
/// it holds at most one connection more than the emptiest shard. Decided and counted under the lock
/// of `LO`, under which the socket is added too, so two connects at once cannot both take it.
fn take_lo() -> Option<Hold> {
    let least = (0..k()).map(|i| SHARD_LOAD[i].load(Ordering::Relaxed)).min().unwrap_or(0) as usize;
    let lo = stack_for(LO);
    let s = lo.as_ref()?;
    if PENDING[0].load(Ordering::Acquire) != 0 { return None; }
    let (busy, open) = lo_use(&s.socket_set, stack_now());
    if busy != 0 || open > least + 2 { return None; }
    Some(Hold::take(0))
}

/// The stack a new TCP connect to `remote` (netns 0, routed to `LO`) is born on. `LO` while it has no
/// other busy connection: a shard gains nothing then, and none need be built. Else a shard, unless the
/// switch is off, no registered listener covers `remote`, or a copy could not be made. The caller keeps the
/// `Hold` until the socket is there, or never will be.
pub(crate) fn place(remote: IpEndpoint) -> (Sid, Option<Hold>) {
    if k() == 0 || lotap::lo_observed() { return (LO, None); }
    if let Some(h) = take_lo() { return (LO, Some(h)); }
    pick(remote).map_or((LO, None), |(s, h)| (s, Some(h)))
}

/// The least loaded shard, with a copy of every listener that covers `remote`.
fn pick(remote: IpEndpoint) -> Option<(Sid, Hold)> {
    let kk = k();
    if kk == 0 { return None; }
    let start = RR.fetch_add(1, Ordering::Relaxed) as usize;
    let mut best = start % kk;
    for j in 1..kk {
        let c = (start + j) % kk;
        if SHARD_LOAD[c].load(Ordering::Relaxed) < SHARD_LOAD[best].load(Ordering::Relaxed) { best = c; }
    }
    let hold = Hold::take(1 + best);
    let mut placed = false;
    for _ in 0..4 {
        let lids = listen::covering(remote);
        if lids.is_empty() { return None; }
        if !ensure(best) { return None; }
        let sid = sid_of(best);
        let mut stale = false;
        for (lid, local, v6only) in lids {
            if !listen::create(sid, lid, local, v6only) { return None; }
            // The listener may have closed since the snapshot (`destroy_all` ran before the copy
            // existed): take the copy off again, as `latestack::adopt` does.
            stale |= listen::recheck(sid, lid);
        }
        // A copy was stale: the port may have been listened on again meanwhile; look again.
        if !stale { placed = true; break; }
    }
    if !placed { return None; }
    let sid = sid_of(best);
    SHARD_LOAD[best].fetch_add(1, Ordering::Relaxed);
    Some((sid, hold))
}

/// True if a live TCP socket (one without a descriptor too) has this local and remote endpoint already: on `sid`, or for `LO`
/// and the shards on any of them, as they are one host. The SYN of a second one would reach another listener copy
/// than the first, which refuses it only on its own stack. Takes stack locks, one at a time.
pub(crate) fn tuple_used(sid: Sid, local_port: u16, remote: IpEndpoint) -> bool {
    let used = |sid: Sid| stack_for(sid).as_ref().map_or(false, |s| {
        let Some(addr) = s.interface.get_source_address(&remote.addr) else { return false };
        s.socket_set.iter().any(|(_, sk)| matches!(sk, smoltcp::socket::Socket::Tcp(t)
            if t.remote_endpoint() == Some(remote) && t.local_endpoint() == Some(IpEndpoint::new(addr, local_port))
                && !matches!(t.state(), tcp::State::Closed | tcp::State::Listen | tcp::State::TimeWait)))
    });
    if sid != LO && (sid as usize) < iface::SHARD_BASE { return used(sid); }
    used(LO) || built_sids().any(used)
}

/// `/proc/net/loshard`: the switch, the busy and open TCP sockets of `LO` and the sockets with large buffers on it and the shards, then one line per built shard with its live TCP socket count
/// (what the leak check in `loshardtest` compares), the placement load and its listener copies.
pub(crate) fn proc_loshard(w: &mut dyn core::fmt::Write) {
    let _ = writeln!(w, "k {}", k());
    let _ = writeln!(w, "observed {}", lotap::lo_observed() as u8);
    let (busy, open) = stack_for(LO).as_ref().map_or((0, 0), |s| lo_use(&s.socket_set, stack_now()));
    let _ = writeln!(w, "lo busy {} open {} large {}", busy, open, big_of(LO).load(Ordering::Relaxed));
    for sid in built_sids() {
        let i = sid as usize - iface::SHARD_BASE;
        let (tcp, listens) = {
            let st = stack_for(sid);
            match st.as_ref() {
                Some(s) => (s.socket_set.iter().filter(|(_, sk)| matches!(sk, smoltcp::socket::Socket::Tcp(_))).count(), s.listens.len()),
                None => (0, 0),
            }
        };
        let _ = writeln!(w, "shard {} sid {} tcp {} load {} listens {}", i, sid, tcp, SHARD_LOAD[i].load(Ordering::Relaxed), listens);
    }
}
