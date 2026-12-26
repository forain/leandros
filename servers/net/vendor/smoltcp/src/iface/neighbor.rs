// Heads up! Before working on this file you should read, at least,
// the parts of RFC 1122 that discuss ARP.

use core::sync::atomic::{AtomicU64, Ordering};
use heapless::LinearMap;

use crate::config::IFACE_NEIGHBOR_CACHE_COUNT;
use crate::time::{Duration, Instant};
use crate::wire::{HardwareAddress, IpAddress};

/// A cached neighbor.
///
/// A neighbor mapping translates from a protocol address to a hardware address,
/// and contains the timestamp past which the mapping should be discarded.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Neighbor {
    hardware_addr: HardwareAddress,
    expires_at: Instant,
}

/// LEANDROS: a neighbor for a listing. No hardware address: asked for, no
/// answer yet. `fresh`: confirmed within the lifetime of an entry.
#[derive(Debug, Clone, Copy)]
pub struct Neigh {
    pub addr: IpAddress,
    pub hardware_addr: Option<HardwareAddress>,
    pub fresh: bool,
}

/// An answer to a neighbor cache lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) enum Answer {
    /// The neighbor address is in the cache and not expired.
    Found(HardwareAddress),
    /// The neighbor address is not in the cache, or has expired.
    NotFound,
    /// The neighbor address is not in the cache, or has expired,
    /// and a lookup has been made recently.
    RateLimited,
}

impl Answer {
    /// Returns whether a valid address was found.
    pub(crate) fn found(&self) -> bool {
        match self {
            Answer::Found(_) => true,
            _ => false,
        }
    }
}

/// LEANDROS: neighbor cache counters over all interfaces: [packets dropped
/// for an unresolved neighbor (NeighborPending), sends through a stale
/// entry, refresh requests sent, entries refreshed by traffic].
pub static NEIGHBOR_STATS: [AtomicU64; 4] =
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
pub(crate) const NS_PENDING: usize = 0;
pub(crate) const NS_STALE: usize = 1;
pub(crate) const NS_PROBE: usize = 2;
pub(crate) const NS_REFRESH: usize = 3;
pub(crate) fn neighbor_stat(i: usize) {
    NEIGHBOR_STATS[i].fetch_add(1, Ordering::Relaxed);
}

/// A neighbor cache backed by a map.
#[derive(Debug)]
pub struct Cache {
    storage: LinearMap<IpAddress, Neighbor, IFACE_NEIGHBOR_CACHE_COUNT>,
    // LEANDROS: an expired entry that was used (see `lookup_stale`) and
    // wants a refresh request: (our source address, the neighbor).
    probe: Option<(IpAddress, IpAddress)>,
    probe_silent_until: Instant,
    // LEANDROS: the addresses asked for and not answered yet (Linux's
    // NUD_INCOMPLETE and NUD_FAILED); only their answers add an entry.
    asked: [Option<Asked>; ASKED],
    // How many of them, so that a frame costs no look at an empty list.
    asked_len: usize,
}

/// LEANDROS: addresses remembered; each is asked for at most once a second.
const ASKED: usize = 32;

/// LEANDROS: a neighbor that has not answered.
#[derive(Debug, Clone, Copy)]
struct Asked {
    addr: IpAddress,
    /// The last request.
    at: Instant,
    /// Requests of this round without an answer.
    tries: u8,
    /// A whole round had no answer, and nothing was heard from it since.
    dead: bool,
}

impl Cache {
    /// LEANDROS: how long after a request its answer is taken.
    const ANSWER_TIME: Duration = Duration::from_millis(8_000);

    /// Minimum delay between discovery requests, in milliseconds.
    pub(crate) const SILENT_TIME: Duration = Duration::from_millis(1_000);

    /// Neighbor entry lifetime, in milliseconds.
    pub(crate) const ENTRY_LIFETIME: Duration = Duration::from_millis(60_000);

    /// LEANDROS: how long past its expiry an entry is still used (Linux's
    /// NUD_STALE) while a refresh request is out. Upstream drops every
    /// packet to a neighbor whose entry expired and sends a request
    /// instead, once a minute for a busy peer: one lost ICMP echo reply
    /// a minute (1-2 % of 1 s pings), one lost TCP segment and an RTO
    /// stall a minute.
    pub(crate) const STALE_LIFETIME: Duration = Duration::from_millis(60_000);

    /// LEANDROS: requests without an answer, a second apart, after which the
    /// neighbor counts as unreachable (Linux mcast_solicit, ucast_solicit).
    pub(crate) const MAX_TRIES: u8 = 3;

    /// Create a cache.
    pub fn new() -> Self {
        Self {
            storage: LinearMap::new(),
            probe: None,
            probe_silent_until: Instant::from_millis(0),
            asked: [None; ASKED],
            asked_len: 0,
        }
    }

    fn asked_for(&self, addr: &IpAddress) -> Option<&Asked> {
        self.asked.iter().flatten().find(|e| e.addr == *addr)
    }

    /// LEANDROS: a request for `addr` was sent.
    pub(crate) fn note_request(&mut self, addr: IpAddress, timestamp: Instant) {
        if let Some(e) = self.asked.iter_mut().flatten().find(|e| e.addr == addr) {
            // A round that nobody went on with is over.
            let old = timestamp >= e.at + Self::ANSWER_TIME;
            e.tries = if old { 1 } else { e.tries.saturating_add(1) };
            e.at = timestamp;
            return;
        }
        // The one asked for longest ago makes room.
        let slot = self
            .asked
            .iter_mut()
            .min_by_key(|e| e.as_ref().map(|e| e.at));
        if let Some(slot) = slot {
            self.asked_len += slot.is_none() as usize;
            *slot = Some(Asked {
                addr,
                at: timestamp,
                tries: 1,
                dead: false,
            });
        }
    }

    /// LEANDROS: true, once a round, when `addr` did not answer MAX_TRIES
    /// requests and the last had its second: it is `dead`, its entry goes
    /// and the next request begins another round.
    pub(crate) fn give_up(&mut self, addr: &IpAddress, timestamp: Instant) -> bool {
        let Some(e) = self.asked.iter_mut().flatten().find(|e| e.addr == *addr) else {
            return false;
        };
        if e.tries < Self::MAX_TRIES
            || timestamp < e.at + Self::SILENT_TIME
            || timestamp >= e.at + Self::ANSWER_TIME
        {
            return false;
        }
        e.tries = 0;
        e.dead = true;
        self.storage.remove(addr);
        true
    }

    /// LEANDROS: `addr` left a whole round of requests unanswered and was
    /// not heard from since.
    pub(crate) fn is_dead(&self, addr: &IpAddress) -> bool {
        self.asked_for(addr).is_some_and(|e| e.dead)
    }

    /// LEANDROS: `addr` was heard from (its router advertisement).
    pub(crate) fn heard(&mut self, addr: &IpAddress) {
        if let Some(e) = self.asked.iter_mut().flatten().find(|e| e.addr == *addr) {
            e.dead = false;
        }
    }

    /// LEANDROS: may an answer for `addr` be taken: there is an entry (it may
    /// have expired) or it was asked for a short time ago.
    pub(crate) fn expects(&self, addr: &IpAddress, timestamp: Instant) -> bool {
        self.storage.contains_key(addr)
            || self
                .asked_for(addr)
                .is_some_and(|e| timestamp < e.at + Self::ANSWER_TIME)
    }

    /// LEANDROS: a frame came from `hardware_addr`, so every entry that
    /// maps to it is reachable and lives on (upstream's later
    /// `reset_expiry_if_existing`, which only covers on-link sources; this
    /// also covers the router of traffic from off-link hosts). Only ARP /
    /// NDISC replace a mapping.
    pub(crate) fn refresh(&mut self, hardware_addr: HardwareAddress, timestamp: Instant) {
        let e = timestamp + Self::ENTRY_LIFETIME;
        for (_, n) in self.storage.iter_mut() {
            if n.hardware_addr == hardware_addr && e > n.expires_at {
                // Count only refreshes that saved an entry from expiring
                // within the next 30 s (not one per frame).
                if n.expires_at < timestamp + Duration::from_millis(30_000) {
                    neighbor_stat(NS_REFRESH);
                }
                n.expires_at = e;
            }
        }
        // It lives, so its unanswered refresh requests don't count.
        if self.asked_len != 0 {
            let storage = &self.storage;
            let it = |a: &IpAddress| storage.get(a).is_some_and(|n| n.hardware_addr == hardware_addr);
            Self::answered(&mut self.asked, &mut self.asked_len, it);
        }
    }

    fn answered(asked: &mut [Option<Asked>; ASKED], len: &mut usize, by: impl Fn(&IpAddress) -> bool) {
        for a in asked.iter_mut() {
            if a.as_ref().is_some_and(|a| by(&a.addr)) {
                *a = None;
                *len -= 1;
            }
        }
    }

    /// LEANDROS: the hardware address of an entry that expired less than
    /// STALE_LIFETIME ago. The caller sends with it and asks for a
    /// refresh (`want_probe`).
    pub(crate) fn lookup_stale(
        &self,
        protocol_addr: &IpAddress,
        timestamp: Instant,
    ) -> Option<HardwareAddress> {
        let n = self.storage.get(protocol_addr)?;
        if timestamp < n.expires_at + Self::STALE_LIFETIME {
            Some(n.hardware_addr)
        } else {
            None
        }
    }

    /// LEANDROS: ask for a refresh request to `neighbor` (sent from `src`)
    /// on the next poll; at most one a second.
    pub(crate) fn want_probe(&mut self, src: IpAddress, neighbor: IpAddress, timestamp: Instant) {
        if self.probe.is_none() && timestamp >= self.probe_silent_until {
            self.probe = Some((src, neighbor));
        }
    }

    /// LEANDROS: the pending refresh request, if any (taken).
    pub(crate) fn take_probe(&mut self, timestamp: Instant) -> Option<(IpAddress, IpAddress)> {
        let p = self.probe.take()?;
        self.probe_silent_until = timestamp + Self::SILENT_TIME;
        Some(p)
    }

    /// LEANDROS: put back a refresh request the device had no room for.
    pub(crate) fn return_probe(&mut self, p: (IpAddress, IpAddress)) {
        if self.probe.is_none() {
            self.probe = Some(p);
        }
    }

    pub fn fill(
        &mut self,
        protocol_addr: IpAddress,
        hardware_addr: HardwareAddress,
        timestamp: Instant,
    ) -> bool {
        debug_assert!(protocol_addr.is_unicast());
        debug_assert!(hardware_addr.is_unicast());

        let expires_at = timestamp + Self::ENTRY_LIFETIME;
        self.fill_with_expiration(protocol_addr, hardware_addr, expires_at)
    }

    pub fn fill_with_expiration(
        &mut self,
        protocol_addr: IpAddress,
        hardware_addr: HardwareAddress,
        expires_at: Instant,
    ) -> bool {
        debug_assert!(protocol_addr.is_unicast());
        debug_assert!(hardware_addr.is_unicast());

        // LEANDROS: it answered.
        Self::answered(&mut self.asked, &mut self.asked_len, |a| *a == protocol_addr);
        // LEANDROS: true when an entry was added or its MAC changed.
        let mut changed = true;
        let neighbor = Neighbor {
            expires_at,
            hardware_addr,
        };
        match self.storage.insert(protocol_addr, neighbor) {
            Ok(Some(old_neighbor)) => {
                // An entry that had already expired counts as new.
                changed = old_neighbor.hardware_addr != hardware_addr
                    || old_neighbor.expires_at + Self::ENTRY_LIFETIME < expires_at;
                if old_neighbor.hardware_addr != hardware_addr {
                    net_trace!(
                        "replaced {} => {} (was {})",
                        protocol_addr,
                        hardware_addr,
                        old_neighbor.hardware_addr
                    );
                }
            }
            Ok(None) => {
                net_trace!("filled {} => {} (was empty)", protocol_addr, hardware_addr);
            }
            Err((protocol_addr, neighbor)) => {
                // If we're going down this branch, it means the cache is full, and we need to evict an entry.
                let old_protocol_addr = *self
                    .storage
                    .iter()
                    .min_by_key(|(_, neighbor)| neighbor.expires_at)
                    .expect("empty neighbor cache storage")
                    .0;

                let _old_neighbor = self.storage.remove(&old_protocol_addr).unwrap();
                match self.storage.insert(protocol_addr, neighbor) {
                    Ok(None) => {
                        net_trace!(
                            "filled {} => {} (evicted {} => {})",
                            protocol_addr,
                            hardware_addr,
                            old_protocol_addr,
                            _old_neighbor.hardware_addr
                        );
                    }
                    // We've covered everything else above.
                    _ => unreachable!(),
                }
            }
        }
        changed
    }

    pub(crate) fn lookup(&self, protocol_addr: &IpAddress, timestamp: Instant) -> Answer {
        // LEANDROS: no such neighbor can exist, so nothing is asked for either.
        if !protocol_addr.is_unicast() {
            return Answer::RateLimited;
        }

        if let Some(&Neighbor {
            expires_at,
            hardware_addr,
        }) = self.storage.get(protocol_addr)
        {
            if timestamp < expires_at {
                return Answer::Found(hardware_addr);
            }
        }

        // LEANDROS: a second between two requests for one neighbor. Upstream
        // has one such limit for all of them, so that several unanswered
        // ones took each other's turns and those of the living.
        if self
            .asked_for(protocol_addr)
            .is_some_and(|e| timestamp < e.at + Self::SILENT_TIME)
        {
            Answer::RateLimited
        } else {
            Answer::NotFound
        }
    }

    /// LEANDROS: the entries as Linux's neighbour table shows them, and the
    /// addresses that were asked for a short time ago without an answer.
    pub(crate) fn entries(&self, now: Instant) -> impl Iterator<Item = Neigh> + '_ {
        let known = self.storage.iter().filter(move |(_, n)| now < n.expires_at + Self::STALE_LIFETIME).map(move |(a, n)| Neigh {
            addr: *a,
            hardware_addr: Some(n.hardware_addr),
            fresh: now < n.expires_at,
        });
        let asked = self
            .asked
            .iter()
            .flatten()
            .filter(move |e| now < e.at + Self::ANSWER_TIME && !self.storage.contains_key(&e.addr))
            .map(|e| Neigh { addr: e.addr, hardware_addr: None, fresh: false });
        known.chain(asked)
    }

    pub(crate) fn flush(&mut self) {
        self.storage.clear();
        self.probe = None;
    }
}

#[cfg(feature = "medium-ethernet")]
#[cfg(test)]
mod test {
    use super::*;
    use crate::wire::ip::test::{MOCK_IP_ADDR_1, MOCK_IP_ADDR_2, MOCK_IP_ADDR_3, MOCK_IP_ADDR_4};

    use crate::wire::EthernetAddress;

    const HADDR_A: HardwareAddress = HardwareAddress::Ethernet(EthernetAddress([0, 0, 0, 0, 0, 1]));
    const HADDR_B: HardwareAddress = HardwareAddress::Ethernet(EthernetAddress([0, 0, 0, 0, 0, 2]));
    const HADDR_C: HardwareAddress = HardwareAddress::Ethernet(EthernetAddress([0, 0, 0, 0, 0, 3]));
    const HADDR_D: HardwareAddress = HardwareAddress::Ethernet(EthernetAddress([0, 0, 0, 0, 0, 4]));

    #[test]
    fn test_fill_reports_change() {
        let mut cache = Cache::new();
        let now = Instant::from_millis(0);
        // New entry: changed.
        assert!(cache.fill(MOCK_IP_ADDR_1, HADDR_A, now));
        // Same mapping refilled: not a change (the interface epoch is not bumped).
        assert!(!cache.fill(MOCK_IP_ADDR_1, HADDR_A, now));
        assert!(!cache.fill(MOCK_IP_ADDR_1, HADDR_A, now + Duration::from_millis(5)));
        // Changed MAC: change.
        assert!(cache.fill(MOCK_IP_ADDR_1, HADDR_B, now));
        // Same mapping after the entry expired: change (waiters may now proceed).
        let later = now + Cache::ENTRY_LIFETIME + Duration::from_millis(10);
        assert!(cache.fill(MOCK_IP_ADDR_1, HADDR_B, later));
    }

    #[test]
    fn test_fill() {
        let mut cache = Cache::new();

        assert!(!cache
            .lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0))
            .found());
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_2, Instant::from_millis(0))
            .found());

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::Found(HADDR_A)
        );
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_2, Instant::from_millis(0))
            .found());
        assert!(!cache
            .lookup(
                &MOCK_IP_ADDR_1,
                Instant::from_millis(0) + Cache::ENTRY_LIFETIME * 2
            )
            .found(),);

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(0));
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_2, Instant::from_millis(0))
            .found());
    }

    #[test]
    fn test_expire() {
        let mut cache = Cache::new();

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::Found(HADDR_A)
        );
        assert!(!cache
            .lookup(
                &MOCK_IP_ADDR_1,
                Instant::from_millis(0) + Cache::ENTRY_LIFETIME * 2
            )
            .found(),);
    }

    #[test]
    fn test_replace() {
        let mut cache = Cache::new();

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::Found(HADDR_A)
        );
        cache.fill(MOCK_IP_ADDR_1, HADDR_B, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::Found(HADDR_B)
        );
    }

    #[test]
    fn test_evict() {
        let mut cache = Cache::new();

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(100));
        cache.fill(MOCK_IP_ADDR_2, HADDR_B, Instant::from_millis(50));
        cache.fill(MOCK_IP_ADDR_3, HADDR_C, Instant::from_millis(200));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_2, Instant::from_millis(1000)),
            Answer::Found(HADDR_B)
        );
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_4, Instant::from_millis(1000))
            .found());

        cache.fill(MOCK_IP_ADDR_4, HADDR_D, Instant::from_millis(300));
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_2, Instant::from_millis(1000))
            .found());
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_4, Instant::from_millis(1000)),
            Answer::Found(HADDR_D)
        );
    }

    #[test]
    fn test_hush() {
        let mut cache = Cache::new();

        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::NotFound
        );

        cache.note_request(MOCK_IP_ADDR_1, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(100)),
            Answer::RateLimited
        );
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(2000)),
            Answer::NotFound
        );
    }

    /// LEANDROS: the limit is per neighbor.
    #[test]
    fn test_hush_only_the_one_asked_for() {
        let mut cache = Cache::new();
        let at = Instant::from_millis;
        cache.note_request(MOCK_IP_ADDR_1, at(0));
        assert_eq!(cache.lookup(&MOCK_IP_ADDR_1, at(1)), Answer::RateLimited);
        assert_eq!(cache.lookup(&MOCK_IP_ADDR_2, at(1)), Answer::NotFound);
    }

    /// LEANDROS: three requests a second apart, then it is given up, once.
    #[test]
    fn test_give_up() {
        let mut cache = Cache::new();
        let at = Instant::from_millis;
        for t in [0, 1000, 2000] {
            assert!(!cache.give_up(&MOCK_IP_ADDR_1, at(t)));
            cache.note_request(MOCK_IP_ADDR_1, at(t));
        }
        assert!(!cache.give_up(&MOCK_IP_ADDR_1, at(2999)));
        assert!(!cache.is_dead(&MOCK_IP_ADDR_1));
        assert!(cache.give_up(&MOCK_IP_ADDR_1, at(3000)));
        assert!(cache.is_dead(&MOCK_IP_ADDR_1));
        // The next round.
        cache.note_request(MOCK_IP_ADDR_1, at(3000));
        assert!(!cache.give_up(&MOCK_IP_ADDR_1, at(4000)));
        assert!(cache.is_dead(&MOCK_IP_ADDR_1));
        cache.fill(MOCK_IP_ADDR_1, HADDR_A, at(4100));
        assert!(!cache.is_dead(&MOCK_IP_ADDR_1));

        // Requests far apart make no round.
        for t in [0, 10_000, 20_000, 30_000] {
            cache.note_request(MOCK_IP_ADDR_2, at(t));
        }
        assert!(!cache.give_up(&MOCK_IP_ADDR_2, at(31_000)));

        // Traffic from it counts as an answer.
        for t in [0, 1000, 2000] {
            cache.note_request(MOCK_IP_ADDR_1, at(t));
        }
        cache.refresh(HADDR_A, at(2500));
        assert!(!cache.give_up(&MOCK_IP_ADDR_1, at(3000)));
    }

    #[test]
    fn test_flush() {
        let mut cache = Cache::new();

        cache.fill(MOCK_IP_ADDR_1, HADDR_A, Instant::from_millis(0));
        assert_eq!(
            cache.lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0)),
            Answer::Found(HADDR_A)
        );
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_2, Instant::from_millis(0))
            .found());

        cache.flush();
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0))
            .found());
        assert!(!cache
            .lookup(&MOCK_IP_ADDR_1, Instant::from_millis(0))
            .found());
    }
}
