//! Netns-0 loopback shards (lane loshardB, design `loshard.md`).
//!
//! One `Interface` + `SocketSet` is one lock, and every loopback TCP pair in netns 0 used to share
//! it. With `/proc/sys/net/core/loshard` = K > 0 a `connect()` to a registered loopback listener
//! picks one of K extra loopback stacks (sids `SHARD_BASE + k`), puts a copy of that listener on it
//! and creates the client socket there: the SYN, SYN-ACK and the accepted child never leave the
//! shard's `LoopDev`, so each pair contends only with itself. Nothing ever migrates. K = 0 (the
//! default) means `place` answers `None` and every pair is born on `LO`, as before. Shards are built
//! when first picked and never freed; lowering K only stops new placements.

use super::*;
use core::sync::atomic::AtomicU32;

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

/// A shard that holds no socket and may get no new one (switched off): nothing to poll.
pub(crate) fn idle(sid: Sid) -> bool {
    let Some(i) = (sid as usize).checked_sub(iface::SHARD_BASE) else { return false };
    k() == 0 && SHARD_LOAD[i].load(Ordering::Relaxed) == 0
}

/// True for a shard with no timer due, no socket to look at and no frame queued: a daemon pass need
/// not poll it. A pass polls every built shard otherwise, under the lock its pairs run on, for
/// traffic that is none of its business.
pub(crate) fn settled(s: &mut NetStack, sid: Sid) -> bool {
    if (sid as usize) < iface::SHARD_BASE || s.loopback_dev.as_ref().map_or(true, |d| d.queued() != 0) { return false; }
    apply_tcp_limits(s);
    s.interface.poll_delay(stack_now(), &s.socket_set).map_or(true, |d| d.total_micros() > 0)
}

/// Big (2 MiB) TCP sockets a stack's set may hold: the usual 48, a share of it per shard.
pub(crate) fn big_cap(sid: Sid) -> usize {
    if (sid as usize) < iface::SHARD_BASE { return TCP_BIG_SOCKETS; }
    (TCP_BIG_SOCKETS / k().max(1)).max(4)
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

/// The shard a new TCP connect to `remote` (netns 0, routed to `LO`) is born in, or `None` (stay on
/// `LO`): switch off, or no registered listener covers `remote`, or a copy could not be made.
pub(crate) fn place(remote: IpEndpoint) -> Option<Sid> {
    let kk = k();
    if kk == 0 || lotap::lo_observed() { return None; }
    let start = RR.fetch_add(1, Ordering::Relaxed) as usize;
    let mut best = start % kk;
    for j in 1..kk {
        let c = (start + j) % kk;
        if SHARD_LOAD[c].load(Ordering::Relaxed) < SHARD_LOAD[best].load(Ordering::Relaxed) { best = c; }
    }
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
    Some(sid)
}

/// `/proc/net/loshard`: the switch, then one line per built shard with its live TCP socket count
/// (what the leak check in `loshardtest` compares), the placement load and its listener copies.
pub(crate) fn proc_loshard(w: &mut dyn core::fmt::Write) {
    let _ = writeln!(w, "k {}", k());
    let _ = writeln!(w, "observed {}", lotap::lo_observed() as u8);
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
