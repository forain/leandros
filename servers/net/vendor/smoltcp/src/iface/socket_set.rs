use core::fmt;
use managed::ManagedSlice;

use super::socket_meta::Meta;
use crate::socket::{AnySocket, Socket};

/// Opaque struct with space for storing one socket.
///
/// This is public so you can use it to allocate space for storing
/// sockets when creating an Interface.
#[derive(Debug, Default)]
pub struct SocketStorage<'a> {
    inner: Option<Item<'a>>,
    /// Bumped on every add into this slot, so a handle to a removed socket
    /// never names whatever reuses the slot.
    gen: u16,
}

impl<'a> SocketStorage<'a> {
    pub const EMPTY: Self = Self { inner: None, gen: 0 };
}

/// LEANDROS: lets an `impl Trait` return type capture a lifetime it does not outlive.
pub(crate) trait Captures<'a> {}
impl<'a, T: ?Sized> Captures<'a> for T {}

/// An item of a socket set.
#[derive(Debug)]
pub(crate) struct Item<'a> {
    pub(crate) meta: Meta,
    pub(crate) socket: Socket<'a>,
    /// LEANDROS: bookkeeping of the change set (see `SocketSet`).
    pub(crate) sched: Sched,
}

/// LEANDROS: per-socket flags of the dirty set and the timer index.
#[derive(Debug, Default)]
pub(crate) struct Sched {
    /// Listed in `SocketSet::dirty`.
    in_dirty: bool,
    /// Listed in `SocketSet::touched`.
    in_touched: bool,
    /// Where this socket's entry in `SocketSet::timers` is.
    timer: Option<u32>,
    /// Listed in `SocketSet::stale` (its port index entry may be out of date).
    in_stale: bool,
    /// The port this socket is filed under in `SocketSet::ports` (0: none).
    port: u16,
}

/// LEANDROS: socket kinds that are demultiplexed by a short per-kind list
/// instead of a walk over the whole set.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Raw = 0,
    Icmp = 1,
    #[allow(dead_code)] // needs `socket-dns`
    Dns = 2,
    Dhcp = 3,
}
const KINDS: usize = 4;

fn kind_of(s: &Socket<'_>) -> Option<Kind> {
    match s {
        #[cfg(feature = "socket-raw")]
        Socket::Raw(_) => Some(Kind::Raw),
        #[cfg(feature = "socket-icmp")]
        Socket::Icmp(_) => Some(Kind::Icmp),
        #[cfg(feature = "socket-dns")]
        Socket::Dns(_) => Some(Kind::Dns),
        #[cfg(feature = "socket-dhcpv4")]
        Socket::Dhcpv4(_) => Some(Kind::Dhcp),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// The local port TCP and UDP sockets are matched on (0: none).
fn demux_port(s: &Socket<'_>) -> u16 {
    match s {
        #[cfg(feature = "socket-tcp")]
        Socket::Tcp(t) => t.demux_port(),
        #[cfg(feature = "socket-udp")]
        Socket::Udp(u) => u.demux_port(),
        #[allow(unreachable_patterns)]
        _ => 0,
    }
}

/// The entry of slot `i` in `SocketSet::ports`.
fn port_key(port: u16, i: u32) -> u64 {
    (port as u64) << 32 | i as u64
}

/// A handle, identifying a socket in an Interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SocketHandle(usize);

impl fmt::Display for SocketHandle {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "#{}", self.0 & IDX_MASK)
    }
}

/// An extensible set of sockets.
///
/// The lifetime `'a` is used when storing a `Socket<'a>`.  If you're using
/// owned buffers for your sockets (passed in as `Vec`s) you can use
/// `SocketSet<'static>`.
#[derive(Debug)]
pub struct SocketSet<'a> {
    sockets: ManagedSlice<'a, SocketStorage<'a>>,
    /// Unique per set (process-wide counter): a handle minted by a freed
    /// set never validates against a new set that reuses its owner's id.
    set_gen: u16,
    /// Inert stand-ins handed out for a stale handle (see `get_mut`).
    tomb: alloc::vec::Vec<Socket<'a>>,
    /// LEANDROS: slots whose socket may have something to do: it was
    /// mutated (`get_mut` and friends), added, handed a packet, or reports
    /// `PollAt::Now`. `Interface::poll` egresses only these plus the sockets
    /// whose timer is due, instead of walking the whole set. May hold the
    /// index of a slot that has since been emptied.
    dirty: alloc::vec::Vec<u32>,
    /// Slots whose socket the last poll(s) processed or was handed a packet:
    /// the only sockets whose state a poll can have changed. Drained by the
    /// owner (`swap_touched`).
    touched: alloc::vec::Vec<u32>,
    /// Sockets with a future deadline: (poll_at in microseconds, slot), a
    /// binary heap with the earliest first and room for every slot
    /// (`try_reserve_slot`): a timer that is set needs no memory.
    timers: alloc::vec::Vec<(i64, u32)>,
    /// Slots added since the owner last drained them (`take_added`).
    added: alloc::vec::Vec<u32>,
    /// TCP and UDP sockets by local port, slots ascending: the unicast
    /// demultiplexer looks at the sockets of one port, not at every socket.
    /// LEANDROS: one sorted list of port << 32 | slot with room for every slot
    /// (`try_reserve_slot`): a socket that gets a port needs no memory.
    ports: alloc::vec::Vec<u64>,
    /// Slots a handler may have given a different port since `ports` was
    /// last brought up to date (`refresh_ports`).
    stale: alloc::vec::Vec<u32>,
    /// Slots of the raw, ICMP, DNS and DHCP sockets.
    kinds: [alloc::vec::Vec<u32>; KINDS],
}

/// How many times a stale handle was resolved to a stand-in (diagnostics).
pub static STALE_HITS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

static SET_GEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

// Handle layout: set_gen << 48 | slot_gen << 32 | index.
const IDX_MASK: usize = 0xFFFF_FFFF;


impl<'a> SocketSet<'a> {
    /// Create a socket set using the provided storage.
    pub fn new<SocketsT>(sockets: SocketsT) -> SocketSet<'a>
    where
        SocketsT: Into<ManagedSlice<'a, SocketStorage<'a>>>,
    {
        let sockets = sockets.into();
        let set_gen = SET_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as u16;
        SocketSet {
            sockets,
            set_gen,
            tomb: Self::make_tombs(),
            dirty: alloc::vec::Vec::new(),
            touched: alloc::vec::Vec::new(),
            timers: alloc::vec::Vec::new(),
            added: alloc::vec::Vec::new(),
            ports: alloc::vec::Vec::new(),
            stale: alloc::vec::Vec::new(),
            kinds: Default::default(),
        }
    }

    /// Slot index of `handle` if it names a live socket of this set.
    fn live_index(&self, handle: SocketHandle) -> Option<usize> {
        let idx = handle.0 & IDX_MASK;
        let slot = self.sockets.get(idx)?;
        let ok = slot.inner.is_some()
            && (handle.0 >> 48) as u16 == self.set_gen
            && ((handle.0 >> 32) & 0xFFFF) as u16 == slot.gen;
        ok.then_some(idx)
    }

    /// True if `handle` names a live socket of this set.
    pub fn contains(&self, handle: SocketHandle) -> bool {
        self.live_index(handle).is_some()
    }

    /// Like `get`, but None for a stale handle or a wrong type.
    pub fn try_get<T: AnySocket<'a>>(&self, handle: SocketHandle) -> Option<&T> {
        let i = self.live_index(handle)?;
        T::downcast(&self.sockets[i].inner.as_ref()?.socket)
    }

    /// Like `get_mut`, but None for a stale handle or a wrong type.
    pub fn try_get_mut<T: AnySocket<'a>>(&mut self, handle: SocketHandle) -> Option<&mut T> {
        let i = self.live_index(handle)?;
        self.mark_user(i);
        T::downcast_mut(&mut self.sockets[i].inner.as_mut()?.socket)
    }

    /// Like `remove`, but None for a stale handle.
    pub fn try_remove(&mut self, handle: SocketHandle) -> Option<Socket<'a>> {
        let i = self.live_index(handle)?;
        let it = self.sockets[i].inner.take()?;
        if let Some(p) = it.sched.timer {
            self.timer_out(p as usize);
        }
        self.unfile_port(i as u32, it.sched.port);
        if let Some(k) = kind_of(&it.socket) {
            self.kinds[k as usize].retain(|&x| x != i as u32);
        }
        // A reused slot starts with fresh flags: drop this slot from the
        // work lists so it is not processed twice.
        let i32_ = i as u32;
        if it.sched.in_dirty {
            self.dirty.retain(|&x| x != i32_);
        }
        if it.sched.in_touched {
            self.touched.retain(|&x| x != i32_);
        }
        if it.sched.in_stale {
            self.stale.retain(|&x| x != i32_);
        }
        self.added.retain(|&x| x != i32_);
        Some(it.socket)
    }

    /// Make the next `add` infallible: when no slot is free, grow the owned
    /// storage with a fallible reservation. False when memory is short (the
    /// caller reports ENOMEM); `add` then does not reallocate. Always true for
    /// borrowed storage with a free slot.
    #[cfg(feature = "alloc")]
    pub fn try_reserve_slot(&mut self) -> bool {
        if self.added.try_reserve(1).is_err() { return false; }
        for k in self.kinds.iter_mut() { if k.try_reserve(1).is_err() { return false; } }
        // Room for every slot in the work lists: closing a socket marks it,
        // and must not need memory.
        let n = self.sockets.len() + 1;
        for v in [&mut self.dirty, &mut self.stale, &mut self.touched] {
            if v.try_reserve(n.saturating_sub(v.len())).is_err() { return false; }
        }
        if self.timers.try_reserve(n.saturating_sub(self.timers.len())).is_err() { return false; }
        if self.ports.try_reserve(n.saturating_sub(self.ports.len())).is_err() { return false; }
        if self.sockets.iter().any(|s| s.inner.is_none()) { return true; }
        match &mut self.sockets {
            ManagedSlice::Borrowed(_) => false,
            ManagedSlice::Owned(sockets) => sockets.try_reserve(1).is_ok(),
        }
    }

    /// Add a socket to the set, and return its handle.
    ///
    /// # Panics
    /// This function panics if the storage is fixed-size (not a `Vec`) and is full.
    pub fn add<T: AnySocket<'a>>(&mut self, socket: T) -> SocketHandle {
        fn put<'a>(set_gen: u16, index: usize, slot: &mut SocketStorage<'a>, socket: Socket<'a>) -> SocketHandle {
            net_trace!("[{}]: adding", index);
            slot.gen = slot.gen.wrapping_add(1);
            let handle = SocketHandle(((set_gen as usize) << 48) | ((slot.gen as usize) << 32) | index);
            let mut meta = Meta::default();
            meta.handle = handle;
            slot.inner = Some(Item { meta, socket, sched: Sched::default() });
            handle
        }
        let set_gen = self.set_gen;

        let socket = socket.upcast();

        for (index, slot) in self.sockets.iter_mut().enumerate() {
            if slot.inner.is_none() {
                let kind = kind_of(&socket);
                let h = put(set_gen, index, slot, socket);
                self.mark_user(index);
                self.added.push(index as u32);
                if let Some(k) = kind {
                    self.kinds[k as usize].push(index as u32);
                }
                return h;
            }
        }

        match &mut self.sockets {
            ManagedSlice::Borrowed(_) => panic!("adding a socket to a full SocketSet"),
            #[cfg(feature = "alloc")]
            ManagedSlice::Owned(sockets) => {
                sockets.push(SocketStorage { inner: None, gen: 0 });
                let index = sockets.len() - 1;
                let kind = kind_of(&socket);
                let h = put(set_gen, index, &mut sockets[index], socket);
                self.mark_user(index);
                self.added.push(index as u32);
                if let Some(k) = kind {
                    self.kinds[k as usize].push(index as u32);
                }
                h
            }
        }
    }

    /// Fresh inert sockets, one per variant: closed, unbound, zero-capacity
    /// buffers. Handed out for a stale handle so a racing teardown (stack
    /// reaped between a caller's check and use) yields the errors of a dead
    /// link instead of a panic.
    fn make_tombs() -> alloc::vec::Vec<Socket<'a>> {
        use crate::storage::{PacketBuffer, RingBuffer};
        use alloc::vec::Vec;
        let mut v: Vec<Socket<'a>> = Vec::new();
        #[cfg(feature = "socket-tcp")]
        v.push(Socket::Tcp(crate::socket::tcp::Socket::new(RingBuffer::new(Vec::new()), RingBuffer::new(Vec::new()))));
        #[cfg(feature = "socket-udp")]
        v.push(Socket::Udp(crate::socket::udp::Socket::new(PacketBuffer::new(Vec::new(), Vec::new()), PacketBuffer::new(Vec::new(), Vec::new()))));
        #[cfg(feature = "socket-icmp")]
        v.push(Socket::Icmp(crate::socket::icmp::Socket::new(PacketBuffer::new(Vec::new(), Vec::new()), PacketBuffer::new(Vec::new(), Vec::new()))));
        #[cfg(feature = "socket-raw")]
        v.push(Socket::Raw(crate::socket::raw::Socket::new(crate::wire::IpVersion::Ipv4, crate::wire::IpProtocol::Unknown(0), PacketBuffer::new(Vec::new(), Vec::new()), PacketBuffer::new(Vec::new(), Vec::new()))));
        #[cfg(feature = "socket-dhcpv4")]
        v.push(Socket::Dhcpv4(crate::socket::dhcpv4::Socket::new()));
        v
    }

    fn tombstone<T: AnySocket<'a>>(&mut self) -> &mut T {
        core::sync::atomic::AtomicU32::fetch_add(&STALE_HITS, 1, core::sync::atomic::Ordering::Relaxed);
        let fresh = Self::make_tombs();
        // Reset every stand-in so state written through a previous stale
        // access never leaks into the next one.
        self.tomb = fresh;
        let i = self.tomb.iter().position(|t| T::downcast(t).is_some()).expect("tombstone type");
        T::downcast_mut(&mut self.tomb[i]).expect("tombstone type")
    }

    /// Get a socket from the set by its handle.
    ///
    /// A stale handle (socket removed, slot reused, set gone) never panics:
    /// it resolves to an inert stand-in, so every operation fails like one on
    /// a dead link. Panics only on a live socket of the wrong type.
    pub fn get<T: AnySocket<'a>>(&self, handle: SocketHandle) -> &T {
        match self.sockets.get(self.live_index(handle).unwrap_or(usize::MAX)).and_then(|s| s.inner.as_ref()) {
            Some(item) => {
                T::downcast(&item.socket).expect("handle refers to a socket of a wrong type")
            }
            None => {
                core::sync::atomic::AtomicU32::fetch_add(&STALE_HITS, 1, core::sync::atomic::Ordering::Relaxed);
                let t = self.tomb.iter().find_map(|t| T::downcast(t));
                t.expect("tombstone type")
            }
        }
    }

    /// Get a mutable socket from the set by its handle; a stale handle
    /// resolves to an inert stand-in (see `get`).
    pub fn get_mut<T: AnySocket<'a>>(&mut self, handle: SocketHandle) -> &mut T {
        match self.live_index(handle) {
            Some(i) => {
                self.mark_user(i);
                T::downcast_mut(&mut self.sockets[i].inner.as_mut().expect("live").socket)
                    .expect("handle refers to a socket of a wrong type")
            }
            None => self.tombstone::<T>(),
        }
    }

    /// Remove a socket from the set, without changing its state. A stale
    /// handle is a no-op (returns None).
    pub fn remove(&mut self, handle: SocketHandle) -> Option<Socket<'a>> {
        net_trace!("[{}]: removing", handle.0);
        self.try_remove(handle)
    }

    /// Get an iterator to the inner sockets.
    pub fn iter(&self) -> impl Iterator<Item = (SocketHandle, &Socket<'a>)> {
        self.items().map(|i| (i.meta.handle, &i.socket))
    }

    /// Get a mutable iterator to the inner sockets.
    ///
    /// LEANDROS: every socket may be changed through it, so all of them
    /// become dirty. Prefer `socket_mut` / `get_mut` for one socket.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SocketHandle, &mut Socket<'a>)> {
        for i in 0..self.sockets.len() {
            self.mark_user(i);
        }
        self.items_mut().map(|i| (i.meta.handle, &mut i.socket))
    }

    /// Iterate every socket in this set.
    pub(crate) fn items(&self) -> impl Iterator<Item = &Item<'a>> + '_ {
        self.sockets.iter().filter_map(|x| x.inner.as_ref())
    }

    /// Iterate every socket in this set.
    pub(crate) fn items_mut(&mut self) -> impl Iterator<Item = &mut Item<'a>> + '_ {
        self.sockets.iter_mut().filter_map(|x| x.inner.as_mut())
    }

    // ── LEANDROS: change set and timer index ────────────────────────────────

    /// The slot index a handle names (live or not).
    pub fn slot_of(handle: SocketHandle) -> usize {
        handle.0 & IDX_MASK
    }

    /// Number of slots (live or empty).
    pub fn slot_count(&self) -> usize {
        self.sockets.len()
    }

    /// The live socket in slot `i`.
    pub fn slot(&self, i: usize) -> Option<(SocketHandle, &Socket<'a>)> {
        self.sockets.get(i)?.inner.as_ref().map(|it| (it.meta.handle, &it.socket))
    }

    pub(crate) fn item_ref(&self, i: usize) -> Option<&Item<'a>> {
        self.sockets.get(i)?.inner.as_ref()
    }

    pub(crate) fn item_mut(&mut self, i: usize) -> Option<&mut Item<'a>> {
        self.sockets.get_mut(i)?.inner.as_mut()
    }

    /// Mutable access to one socket of any kind (None for a stale handle);
    /// marks it dirty.
    pub fn socket_mut(&mut self, handle: SocketHandle) -> Option<&mut Socket<'a>> {
        let i = self.live_index(handle)?;
        self.mark_user(i);
        Some(&mut self.sockets[i].inner.as_mut()?.socket)
    }

    /// Swap the contents of two live sockets (the handles keep their slots).
    pub fn swap_sockets(&mut self, a: SocketHandle, b: SocketHandle) {
        let (Some(i), Some(j)) = (self.live_index(a), self.live_index(b)) else { return };
        if i == j {
            return;
        }
        self.mark_user(i);
        self.mark_user(j);
        let (lo, hi) = if i < j { (i, j) } else { (j, i) };
        let (x, y) = self.sockets.split_at_mut(hi);
        if let (Some(p), Some(q)) = (x[lo].inner.as_mut(), y[0].inner.as_mut()) {
            core::mem::swap(&mut p.socket, &mut q.socket);
        }
        // Re-file the per-kind lists when the two sockets differ in kind.
        let (ki, kj) = (
            self.sockets[i].inner.as_ref().and_then(|x| kind_of(&x.socket)),
            self.sockets[j].inner.as_ref().and_then(|x| kind_of(&x.socket)),
        );
        if ki.map(|k| k as usize) != kj.map(|k| k as usize) {
            // After the swap slot i holds what j held (kind ki) and vice versa.
            if let Some(k) = kj {
                self.kinds[k as usize].retain(|&x| x != i as u32);
                self.kinds[k as usize].push(j as u32);
            }
            if let Some(k) = ki {
                self.kinds[k as usize].retain(|&x| x != j as u32);
                self.kinds[k as usize].push(i as u32);
            }
        }
    }

    /// Iterate the live sockets of one type, mutably, with their slot index.
    /// Does not mark anything: the caller reports the ones it changed.
    pub(crate) fn typed_mut<'s, T: AnySocket<'a> + 's>(
        &'s mut self,
    ) -> impl Iterator<Item = (u32, &'s mut T)> + 's + Captures<'a> {
        self.sockets.iter_mut().enumerate().filter_map(|(i, x)| {
            let it = x.inner.as_mut()?;
            T::downcast_mut(&mut it.socket).map(|s| (i as u32, s))
        })
    }

    /// A handler may have changed the socket in slot `i`: dirty, and its
    /// port entry is re-read before the next demultiplexing.
    pub(crate) fn mark_user(&mut self, i: usize) {
        self.mark_idx(i);
        if let Some(it) = self.sockets.get_mut(i).and_then(|x| x.inner.as_mut()) {
            if !it.sched.in_stale {
                it.sched.in_stale = true;
                self.stale.push(i as u32);
            }
        }
    }

    fn unfile_port(&mut self, i: u32, port: u16) {
        if port == 0 {
            return;
        }
        if let Ok(p) = self.ports.binary_search(&port_key(port, i)) {
            self.ports.remove(p);
        }
    }

    /// Bring the port index up to date with what handlers did since the last call.
    pub(crate) fn refresh_ports(&mut self) {
        if self.stale.is_empty() {
            return;
        }
        let mut stale = core::mem::take(&mut self.stale);
        for &i in stale.iter() {
            let (old, new) = match self.sockets.get_mut(i as usize).and_then(|x| x.inner.as_mut()) {
                Some(it) => {
                    it.sched.in_stale = false;
                    let new = demux_port(&it.socket);
                    let old = it.sched.port;
                    it.sched.port = new;
                    (old, new)
                }
                None => continue,
            };
            if old != new {
                self.unfile_port(i, old);
                if new != 0 {
                    let k = port_key(new, i);
                    if let Err(p) = self.ports.binary_search(&k) {
                        self.ports.insert(p, k);
                    }
                }
            }
        }
        stale.clear();
        self.stale = stale;
    }

    /// Where the sockets of `port` start in `ports`.
    fn bucket_start(&self, port: u16) -> usize {
        self.ports.partition_point(|&k| k < port_key(port, 0))
    }

    /// Number of TCP/UDP sockets filed under `port`.
    pub(crate) fn bucket_len(&self, port: u16) -> usize {
        let from = self.bucket_start(port);
        self.ports[from..].partition_point(|&k| k >> 32 == port as u64)
    }

    /// The `k`-th slot filed under `port` (ascending).
    pub(crate) fn bucket_at(&self, port: u16, k: usize) -> Option<u32> {
        let e = *self.ports.get(self.bucket_start(port) + k)?;
        (e >> 32 == port as u64).then_some(e as u32)
    }

    /// The `k`-th slot of a kind (raw, icmp, dns, dhcp).
    pub(crate) fn kind_at(&self, kind: Kind, k: usize) -> Option<u32> {
        self.kinds[kind as usize].get(k).copied()
    }

    /// The socket in slot `i` if it is of type `T`.
    pub(crate) fn typed_at<T: AnySocket<'a>>(&mut self, i: u32) -> Option<&mut T> {
        let it = self.sockets.get_mut(i as usize)?.inner.as_mut()?;
        T::downcast_mut(&mut it.socket)
    }

    /// Mark the socket in slot `i` dirty.
    pub(crate) fn mark_idx(&mut self, i: usize) {
        if let Some(it) = self.sockets.get_mut(i).and_then(|x| x.inner.as_mut()) {
            if !it.sched.in_dirty {
                it.sched.in_dirty = true;
                self.dirty.push(i as u32);
            }
        }
    }

    /// Mark every socket dirty (an interface-wide change: addresses, routes,
    /// neighbors).
    pub fn mark_all(&mut self) {
        for i in 0..self.sockets.len() {
            self.mark_idx(i);
        }
    }

    /// A packet reached the socket in slot `i`: dirty (it may owe an answer)
    /// and touched (its state may have changed).
    pub(crate) fn hit(&mut self, i: usize) {
        self.mark_idx(i);
        self.touch(i);
    }

    pub(crate) fn touch(&mut self, i: usize) {
        if let Some(it) = self.sockets.get_mut(i).and_then(|x| x.inner.as_mut()) {
            if !it.sched.in_touched {
                it.sched.in_touched = true;
                self.touched.push(i as u32);
            }
        }
    }

    /// Slots currently dirty (may include emptied slots).
    pub fn dirty_slots(&self) -> &[u32] {
        &self.dirty
    }

    /// The slots each of the lists has room for (tests).
    #[cfg(test)]
    pub(crate) fn work_room(&self) -> usize {
        self.dirty.capacity().min(self.stale.capacity()).min(self.touched.capacity()).min(self.ports.capacity())
    }

    /// Swap the work list `list` for the emptied `out`, which must have room
    /// for all of `slots` (see `try_reserve_slot`). Without memory for that
    /// the list stays as it is until the next call, and `out` is empty.
    fn hand_over(list: &mut alloc::vec::Vec<u32>, out: &mut alloc::vec::Vec<u32>, slots: usize) {
        out.clear();
        if out.capacity() >= slots || out.try_reserve(slots).is_ok() {
            core::mem::swap(out, list);
        }
    }

    /// Hand over the slots touched since the last call (replacing `out`).
    pub fn swap_touched(&mut self, out: &mut alloc::vec::Vec<u32>) {
        Self::hand_over(&mut self.touched, out, self.sockets.len());
        out.sort_unstable();
        out.dedup();
        for &i in out.iter() {
            if let Some(it) = self.sockets.get_mut(i as usize).and_then(|x| x.inner.as_mut()) {
                it.sched.in_touched = false;
            }
        }
    }

    /// Hand over the slots added since the last call (replacing `out`).
    pub fn take_added(&mut self, out: &mut alloc::vec::Vec<u32>) {
        out.clear();
        core::mem::swap(out, &mut self.added);
    }

    /// Move the dirty slots into `out` (sorted, deduplicated) and clear them.
    pub(crate) fn take_dirty(&mut self, out: &mut alloc::vec::Vec<u32>) {
        Self::hand_over(&mut self.dirty, out, self.sockets.len());
        out.sort_unstable();
        out.dedup();
        for &i in out.iter() {
            if let Some(it) = self.sockets.get_mut(i as usize).and_then(|x| x.inner.as_mut()) {
                it.sched.in_dirty = false;
            }
        }
    }

    /// Put `e` at place `p` of the timer heap.
    fn timer_at(&mut self, p: usize, e: (i64, u32)) {
        self.timers[p] = e;
        if let Some(it) = self.sockets[e.1 as usize].inner.as_mut() {
            it.sched.timer = Some(p as u32);
        }
    }

    /// Move the entry at place `p`, which is new there, to where it belongs.
    fn timer_sift(&mut self, mut p: usize) {
        let e = self.timers[p];
        while p > 0 && e < self.timers[(p - 1) / 2] {
            self.timer_at(p, self.timers[(p - 1) / 2]);
            p = (p - 1) / 2;
        }
        while let Some(c) = (2 * p + 1..self.timers.len().min(2 * p + 3)).min_by_key(|&c| self.timers[c]) {
            if e < self.timers[c] {
                break;
            }
            self.timer_at(p, self.timers[c]);
            p = c;
        }
        self.timer_at(p, e);
    }

    /// Take the entry at place `p` out of the timer heap.
    fn timer_out(&mut self, p: usize) {
        let last = self.timers.len() - 1;
        self.timers.swap_remove(p);
        if p < last {
            self.timer_sift(p);
        }
    }

    /// Give the socket in slot `i` the timer `at` (None: no timer).
    pub(crate) fn schedule(&mut self, i: usize, at: Option<crate::time::Instant>) {
        let Some(it) = self.sockets.get_mut(i).and_then(|x| x.inner.as_mut()) else { return };
        let old = it.sched.timer.map(|p| p as usize);
        match (old, at.map(|t| (t.total_micros(), i as u32))) {
            (Some(p), Some(e)) if self.timers[p] == e => {}
            (Some(p), Some(e)) => {
                self.timers[p] = e;
                self.timer_sift(p);
            }
            (Some(p), None) => {
                it.sched.timer = None;
                self.timer_out(p);
            }
            (None, Some(e)) => {
                self.timers.push(e);
                self.timer_sift(self.timers.len() - 1);
            }
            (None, None) => {}
        }
    }

    /// The earliest timer.
    pub(crate) fn first_timer(&self) -> Option<crate::time::Instant> {
        self.timers.first().map(|&(t, _)| crate::time::Instant::from_micros(t))
    }

    /// Mark the sockets whose timer is due at `now` dirty.
    pub(crate) fn pop_due(&mut self, now: crate::time::Instant) {
        while let Some(&(t, i)) = self.timers.first() {
            if t > now.total_micros() {
                break;
            }
            self.schedule(i as usize, None);
            self.mark_idx(i as usize);
        }
    }

    /// Timers outstanding (tests).
    pub fn timer_count(&self) -> usize {
        self.timers.len()
    }
}

#[cfg(all(test, feature = "alloc", feature = "socket-udp"))]
mod timer_tests {
    use super::*;
    use crate::storage::PacketBuffer;
    use crate::time::Instant;
    use alloc::{collections::BTreeSet, vec, vec::Vec};

    /// Random timers against a sorted set of them; the list never grows after the slots are reserved.
    #[test]
    fn timers_agree_with_a_sorted_set() {
        let udp = || crate::socket::udp::Socket::new(PacketBuffer::new(vec![], vec![]), PacketBuffer::new(vec![], vec![]));
        let mut set = SocketSet::new(Vec::new());
        let mut handles: Vec<_> = (0..50).map(|_| { assert!(set.try_reserve_slot()); set.add(udp()) }).collect();
        let room = set.timers.capacity();
        assert!(room >= 50);
        let mut model = BTreeSet::new();
        let mut x = 0x5eed_f00d_u64;
        for step in 0..20_000 {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            let (i, t) = ((x >> 8) as usize % 50, (x >> 20) as i64 % 1000);
            match x >> 60 {
                0 => {
                    set.try_remove(handles[i]).unwrap();
                    model.retain(|e: &(i64, u32)| e.1 != i as u32);
                    handles[i] = set.add(udp());
                }
                1 => {
                    set.pop_due(Instant::from_micros(t / 4));
                    model.retain(|e| e.0 > t / 4);
                }
                2 | 3 => {
                    set.schedule(i, None);
                    model.retain(|e| e.1 != i as u32);
                }
                _ => {
                    set.schedule(i, Some(Instant::from_micros(t)));
                    model.retain(|e| e.1 != i as u32);
                    model.insert((t, i as u32));
                }
            }
            assert_eq!(set.timers.first(), model.first(), "step {step}");
            assert_eq!(set.timers.iter().copied().collect::<BTreeSet<_>>(), model);
            for (p, e) in set.timers.iter().enumerate() {
                assert_eq!(set.sockets[e.1 as usize].inner.as_ref().unwrap().sched.timer, Some(p as u32));
            }
        }
        assert_eq!(set.timers.capacity(), room);
    }
}
