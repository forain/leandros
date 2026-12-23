//! Connection tracking behind `ct state`, as Linux's: a flow is NEW until it is
//! answered, only packets the rules accept start one, a plain TCP segment of an
//! unknown connection starts one too (nf_conntrack_tcp_loose), an ICMP error about
//! a known flow is RELATED, and what cannot be the first packet of anything is
//! INVALID. Sequence numbers are not followed. Fragments are looked at one by one:
//! later ones follow the verdict on the first.
//!
//! `fwd` keeps the flows it translates itself. [`between`] is for the packets it
//! routes from one bridge to another as they are, `nfhook` for those of a stack.
//!
//! Locks: `BRIDGED`, `TRACKS` and a `Track` are leaves. The table grows with `try_reserve`;
//! without memory it stays as it is.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::nfeval::{Ifc, Nat, Pkt, CT_EST, CT_INVALID, CT_NEW, CT_REL, CT_UNTRACKED};
use crate::nfnl;
use crate::nfpkt::{self, Ip};
use crate::vifsel::Sid;

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMP6: u8 = 58;
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

const SEC: u64 = 1_000_000_000;
const MIN_FLOWS: usize = 256;
/// Slots a flow can be in.
const WAYS: usize = 8;
/// Flows between bridges, and what one container may have of them.
const MAX_BRIDGED: usize = 32768;
const EACH_BRIDGED: u32 = 4096;
/// Flows of the stacks of one namespace.
const MAX_FLOWS_INIT: usize = 32768;
const MAX_FLOWS_NS: usize = 4096;
/// Flows of one namespace whose destination is translated, and what one sender may have of them: the
/// namespace itself, a host outside.
const MAX_MOVED: usize = 1024;
const EACH_MOVED: [u16; 2] = [768, 256];
/// Translated flows given up at once when there is no room: each look goes over all of them.
const MOVED_BATCH: usize = 16;

/// A flow by the direction of its first packet.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key { v6: bool, l4: u8, a: [u8; 16], b: [u8; 16], ap: u16, bp: u16 }

impl Key {
    /// The flow of a whole TCP or UDP packet.
    pub(crate) fn of(i: &Ip, p: &[u8]) -> Option<Key> {
        if !matches!(i.l4, TCP | UDP) || i.frag.is_some() { return None; }
        let (a, b) = addrs(i.v6, p);
        Some(Key { v6: i.v6, l4: i.l4, a, b, ap: i.sport, bp: i.dport })
    }
    pub(crate) fn from(&self) -> ([u8; 16], u16) { (self.a, self.ap) }
    pub(crate) fn to(&self) -> ([u8; 16], u16) { (self.b, self.bp) }
    /// The same with another destination.
    pub(crate) fn sent_to(&self, (b, bp): ([u8; 16], u16)) -> Key { Key { b, bp, ..*self } }
    fn back(&self) -> Key { Key { a: self.b, b: self.a, ap: self.bp, bp: self.ap, ..*self } }
    /// Chooses the set. With a secret seed; flows that were answered do not lose their place to others.
    fn hash(&self, seed: u64) -> usize {
        let mut h = seed ^ (self.v6 as u64) << 8 ^ self.l4 as u64;
        let mut mix = |v: u64| { h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15); h ^= h >> 32; };
        for c in self.a.chunks_exact(8).chain(self.b.chunks_exact(8)) { mix(u64::from_ne_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]])); }
        mix((self.ap as u64) << 16 | self.bp as u64);
        h as usize
    }
}

#[derive(Clone, Copy)]
struct Flow {
    since: u64, last: u64, replied: bool, est: bool, rst: bool, fins: u8, mark: u32,
    /// Its destination is translated (`Flows::moved`).
    moved: bool,
    /// Who sent the first packet (`Flows::who`).
    by: Sid,
}

impl Flow {
    fn ttl(&self, l4: u8) -> u64 {
        SEC * match (l4, self.replied) {
            (TCP, _) if self.rst => 10,
            (TCP, _) if self.fins != 0 => 120,
            (TCP, _) if self.est => 432_000,
            (TCP, true) => 60,
            (TCP, false) => 120,
            // As Linux: answered for more than two seconds.
            (UDP, true) if self.last.saturating_sub(self.since) > 2 * SEC => 120,
            (UDP | ICMP | ICMP6, _) => 30,
            _ => 600,
        }
    }
    /// What Linux's early drop takes: closed or closing, or never an exchange of some length. Only TCP and UDP know such a
    /// thing; flows of all other protocols are cheap however long they live.
    fn cheap(&self, l4: u8) -> bool { self.closed() || match l4 { TCP => !self.est, UDP => self.ttl(l4) <= 30 * SEC, _ => true } }
    fn closed(&self) -> bool { self.rst || self.fins == 3 }
    fn live(&self, now: u64, l4: u8) -> bool { now.saturating_sub(self.last) < self.ttl(l4) }
}

/// A first fragment: its datagram (addresses and identification), when it came, whether it was accepted.
type Verdict = (Key, u32, u64, bool);
const FRAGS: usize = 8;

struct Flows {
    /// Sets of `WAYS` slots, a power of two of them; empty until the first flow.
    slots: Vec<Option<(Key, Flow)>>, max: usize, seed: u64,
    /// How many slots each sender's flows have, and what one may have once `full` slots are taken.
    count: [u32; 256], each: u32, total: usize, full: usize, swept: u64,
    /// The flows of a namespace's own stacks: a sender is the namespace or an outside host, not a bridge port.
    hosts: bool,
    /// Where `spare` goes on, and until when it does not look again for a sender.
    hand: usize, rest: [u64; 256],
    /// The flows whose destination is translated: as it came and as it is now, sorted; and the other way round.
    /// `held`: how many each sender has. Until `later` none can be had.
    moved: Vec<(Key, Key, Sid)>, unmoved: Vec<(Key, Key)>, held: [u16; 256], later: u64,
    /// By sender the latest verdicts on first fragments, and the next place.
    frags: Vec<(Sid, [Option<Verdict>; FRAGS], usize)>,
}

impl Flows {
    /// The place of the sender of `k` in the counts; `by` is the bridge port, or 1 for a packet from outside.
    /// There an IPv6 host has a whole /64 to choose from. Two may share a place; that makes them share a limit.
    fn who(&self, k: &Key, by: Sid) -> Sid {
        if !self.hosts || by == 0 { return by; }
        let mut a = k.a;
        if k.v6 { a[8..].fill(0); }
        let h = Key { v6: k.v6, l4: 0, a, b: [0; 16], ap: 0, bp: 0 }.hash(self.seed);
        1 + ((h >> 8 ^ h >> 24) % 255) as Sid
    }

    fn set(&self, k: &Key) -> core::ops::Range<usize> {
        let at = (k.hash(self.seed) & (self.slots.len() / WAYS).max(1) - 1) * WAYS;
        at..(at + WAYS).min(self.slots.len())
    }
    fn find(&mut self, now: u64, k: &Key) -> Option<&mut Flow> {
        let r = self.set(k);
        self.slots[r].iter_mut().flatten().find(|e| e.0 == *k && e.1.live(now, k.l4)).map(|e| &mut e.1)
    }

    /// A slot for `k`: a free one, else one of a flow that is over, else in a
    /// larger table, else the oldest one that is closed or that nobody answered,
    /// else the oldest cheap one. None only among eight long exchanges; Linux drops
    /// the packet too when no flow can give way.
    fn slot(&mut self, now: u64, k: &Key) -> Option<usize> {
        loop {
            let r = self.set(k);
            let old = |e: &Option<(Key, Flow)>| e.as_ref().map_or(true, |(k, f)| !f.live(now, k.l4));
            if let Some(i) = r.clone().find(|&i| self.slots[i].is_some_and(|e| e.0 == *k)).or_else(|| r.clone().find(|&i| old(&self.slots[i]))) { return Some(i); }
            if self.slots.len() >= self.max || !self.grow() {
                return r.filter(|&i| self.slots[i].is_some_and(|(k, f)| f.cheap(k.l4)))
                    .min_by_key(|&i| self.slots[i].map_or((false, 0), |(_, f)| (f.replied && !f.closed(), f.last)));
            }
        }
    }

    /// Put the flow `e` (or nothing) into slot `i`.
    fn put(&mut self, i: usize, e: Option<(Key, Flow)>) {
        if let Some((k, f)) = self.slots[i] {
            self.count[f.by as usize] -= 1;
            self.total -= 1;
            if f.moved { self.unmove(&k); }
        }
        if let Some((_, f)) = e { self.count[f.by as usize] += 1; self.total += 1; }
        self.slots[i] = e;
    }

    fn unmove(&mut self, k: &Key) {
        let Ok(at) = self.moved.binary_search_by_key(k, |e| e.0) else { return };
        let (_, now, who) = self.moved.remove(at);
        self.held[who as usize] -= 1;
        if let Ok(at) = self.unmoved.binary_search_by_key(&now, |e| e.0) { self.unmoved.remove(at); }
    }

    /// Room for one more translated flow of `who`. Above its share a sender gives up flows of its own, else those of
    /// others go, but an outside host's never push out the namespace's. Flows that are over go first, then those nobody
    /// answered, then the oldest cheap ones; without any of them there is no room for some milliseconds.
    fn moved_room(&mut self, now: u64, who: Sid) -> bool {
        let over = self.held[who as usize] >= EACH_MOVED[(who != 0) as usize];
        if !over && self.moved.len() < MAX_MOVED { return true; }
        if now < self.later { return false; }
        // The first to go, best last.
        let mut out: [Option<((u8, u64), usize)>; MOVED_BATCH] = [None; MOVED_BATCH];
        for (k, _, by) in &self.moved {
            if if over { *by != who } else { who != 0 && *by == 0 } { continue; }
            let Some(i) = self.set(k).find(|&i| self.slots[i].is_some_and(|e| e.0 == *k)) else { continue };
            let Some((_, f)) = self.slots[i] else { continue };
            let rank = if f.closed() || !f.live(now, k.l4) { 0 } else if !f.cheap(k.l4) { continue } else { 1 + f.replied as u8 };
            let new = ((rank, f.last), i);
            if out[0].is_some_and(|o| o <= new) { continue; }
            let at = out.iter().rposition(|o| o.is_none_or(|o| o > new)).unwrap_or(0);
            out.copy_within(1..=at, 0);
            out[at] = Some(new);
        }
        let mut any = false;
        for ((rank, _), i) in out.into_iter().flatten().rev() {
            if any && rank > 1 { break; }
            self.put(i, None);
            any = true;
        }
        if !any { self.later = now + SEC / 200; }
        any
    }

    /// Forget the flows that `gone` says are.
    fn sweep(&mut self, gone: impl Fn(&Key, &Flow) -> bool) {
        for i in 0..self.slots.len() { if self.slots[i].is_some_and(|(k, f)| gone(&k, &f)) { self.put(i, None); } }
    }

    /// Make room among the flows of `by`, which has its share: one that is over or
    /// closed, else of the first few cheap ones the oldest that nobody answered, else the oldest. A sender without any is
    /// refused for some milliseconds without looking, as each look costs.
    fn spare(&mut self, now: u64, by: Sid) -> bool {
        if now < self.rest[by as usize] { return false; }
        let n = self.slots.len();
        let (mut old, mut cheap): (Option<(usize, (bool, u64))>, u32) = (None, 0);
        for _ in 0..n.min(512) {
            let i = self.hand % n;
            self.hand = i + 1;
            let Some((k, f)) = self.slots[i] else { continue };
            if f.by != by || !f.cheap(k.l4) && f.live(now, k.l4) { continue; }
            if f.closed() || !f.live(now, k.l4) { self.put(i, None); return true; }
            if old.map_or(true, |o| (f.replied, f.last) < o.1) { old = Some((i, (f.replied, f.last))); }
            cheap += 1;
            if cheap == 8 { break; }
        }
        if let Some((i, _)) = old { self.put(i, None); return true; }
        if now.saturating_sub(self.swept) >= SEC {
            self.swept = now;
            self.sweep(|k, f| !f.live(now, k.l4));
            if self.count[by as usize] < self.each { return true; }
        }
        self.rest[by as usize] = now + SEC / 200;
        false
    }

    /// Twice the slots. False without memory; nothing changes then.
    fn grow(&mut self) -> bool {
        let n = (self.slots.len() * 2).max(MIN_FLOWS);
        let mut v = Vec::new();
        if v.try_reserve_exact(n).is_err() { return false; }
        v.resize(n, None);
        let old = core::mem::replace(&mut self.slots, v);
        // A set is shared out among two, so each flow finds a place.
        for e in old.into_iter().flatten() {
            let r = self.set(&e.0);
            if let Some(s) = self.slots[r].iter_mut().find(|s| s.is_none()) { *s = Some(e); }
        }
        true
    }
}

pub(crate) struct Track(Mutex<Flows>);

/// What the tracking says about a packet.
#[derive(Clone, Copy)]
struct Seen { ct: u32, reply: bool, mark: u32, key: Option<Key>, known: bool }

enum Kind { Flow(Key), Error, Untracked, Invalid }

fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }
fn wide(b: &[u8]) -> [u8; 16] { let mut w = [0; 16]; w[..b.len()].copy_from_slice(b); w }
/// Source and destination of the packet that begins with an IP header at `p[0]`.
pub(crate) fn addrs(v6: bool, p: &[u8]) -> ([u8; 16], [u8; 16]) {
    if v6 { (wide(&p[8..24]), wide(&p[24..40])) } else { (wide(&p[12..16]), wide(&p[16..20])) }
}

/// Which flow a packet with these addresses belongs to, by its transport header `l4`.
fn kind(v6: bool, proto: u8, (a, b): ([u8; 16], [u8; 16]), l4: &[u8]) -> Kind {
    let mut k = Key { v6, l4: proto, a, b, ap: 0, bp: 0 };
    let id = if l4.len() >= 6 { be16(l4, 4) } else { 0 };
    match (v6, proto) {
        (_, TCP | UDP) => if l4.len() >= 4 { (k.ap, k.bp) = (be16(l4, 0), be16(l4, 2)); },
        // An echo by its identifier, on the side that asked.
        (false, ICMP) => match l4.first() {
            Some(8 | 13) => k.ap = id,
            Some(0 | 14) => k.bp = id,
            Some(3 | 5 | 11 | 12) => return Kind::Error,
            _ => return Kind::Invalid,
        },
        (true, ICMP6) => match l4.first() {
            Some(128) => k.ap = id,
            Some(129) => k.bp = id,
            Some(1..=4) => return Kind::Error,
            // Neighbour discovery and MLD, as Linux.
            Some(130..=137 | 143) => return Kind::Untracked,
            _ => return Kind::Invalid,
        },
        _ => {}
    }
    Kind::Flow(k)
}

/// The packet an ICMP error quotes (it may be cut off after the ports).
fn quoted(v6: bool, q: &[u8]) -> Option<Key> {
    if q.len() < if v6 { 40 } else { 20 } { return None; }
    let (hl, proto) = if v6 { (40, q[6]) } else { ((q[0] & 15) as usize * 4, q[9]) };
    match kind(v6, proto, addrs(v6, q), q.get(hl..hl + 8)?) { Kind::Flow(k) => Some(k), _ => None }
}

impl Track {
    /// Room for `max` flows, a power of two, `each` of them for one sender.
    /// `hosts`: see `Flows`; a share counts only when half the table is taken then.
    fn new(max: usize, each: u32, hosts: bool) -> Track {
        Track(Mutex::new(Flows { slots: Vec::new(), max, seed: crate::flow_seed(), count: [0; 256], each, total: 0, full: if hosts { max / 2 } else { 0 }, swept: 0, hosts, held: [0; 256], later: 0, hand: 0, rest: [0; 256], moved: Vec::new(), unmoved: Vec::new(), frags: Vec::new() }))
    }

    /// Where the live flow `k` goes since its destination was translated.
    pub(crate) fn moved(&self, now: u64, k: &Key) -> Option<Key> {
        let mut g = self.0.lock();
        let to = g.moved[g.moved.binary_search_by_key(k, |e| e.0).ok()?].1;
        g.find(now, k).map(|_| to)
    }

    /// `k` is a packet of this side. If it answers a flow with a translated destination: the
    /// same packet from the address the other side knows.
    pub(crate) fn unmoved(&self, now: u64, k: &Key) -> Option<Key> {
        let mut g = self.0.lock();
        let was = g.unmoved[g.unmoved.binary_search_by_key(&k.back(), |e| e.0).ok()?].1;
        g.find(now, &was).map(|_| was.back())
    }

    /// From now on the flow `k` goes to where `to` says. False when that is taken by another flow, or without room:
    /// `k` is forgotten then, so that its next packet asks again.
    pub(crate) fn move_to(&self, now: u64, k: &Key, to: Key) -> bool {
        let mut g = self.0.lock();
        if Self::moving(&mut g, now, k, to) { return true; }
        for i in g.set(k) { if g.slots[i].is_some_and(|e| e.0 == *k) { g.put(i, None); } }
        false
    }

    fn moving(g: &mut Flows, now: u64, k: &Key, to: Key) -> bool {
        g.unmove(k);
        if g.find(now, &to).is_some() || g.find(now, &to.back()).is_some() { return false; }
        if let Ok(at) = g.unmoved.binary_search_by_key(&to, |e| e.0) {
            let was = g.unmoved[at].1;
            if g.find(now, &was).is_some() { return false; }
            g.unmove(&was);
        }
        let Some(who) = g.find(now, k).map(|f| f.by) else { return false };
        if !g.moved_room(now, who) || g.moved.try_reserve(1).is_err() || g.unmoved.try_reserve(1).is_err() { return false; }
        let Some(f) = g.find(now, k) else { return false };
        f.moved = true;
        if let Err(at) = g.moved.binary_search_by_key(k, |e| e.0) { g.moved.insert(at, (*k, to, who)); g.held[who as usize] += 1; }
        if let Err(at) = g.unmoved.binary_search_by_key(&to, |e| e.0) { g.unmoved.insert(at, (to, *k)); }
        true
    }

    /// Look the packet up and note it with its flow, if there is one. `alias`: which flow it belongs to when its
    /// addresses do not say.
    fn see(&self, now: u64, i: &Ip, p: &[u8], alias: Option<Key>) -> Seen {
        let l4 = &p[i.l4off..i.len];
        let none = |ct| Seen { ct, reply: false, mark: 0, key: None, known: false };
        let k = match kind(i.v6, i.l4, addrs(i.v6, p), l4) {
            Kind::Flow(k) => alias.unwrap_or(k),
            Kind::Untracked => return none(CT_UNTRACKED),
            Kind::Invalid => return none(CT_INVALID),
            Kind::Error => {
                let Some(q) = l4.get(8..).and_then(|q| quoted(i.v6, q)) else { return none(CT_INVALID) };
                // It has to go to the one that sent what it quotes.
                if q.a != addrs(i.v6, p).1 { return none(CT_INVALID); }
                let mut g = self.0.lock();
                // As Linux: the error goes the other way than the packet it is about.
                let hit = match g.find(now, &q) { Some(f) => Some((f.mark, true)), None => g.find(now, &q.back()).map(|f| (f.mark, false)) };
                return hit.map_or(none(CT_INVALID), |(mark, reply)| Seen { ct: CT_REL, reply, mark, key: None, known: true });
            }
        };
        let mut g = self.0.lock();
        let opens = i.l4 == TCP && i.tcp_flags & (SYN | ACK | RST) == SYN;
        for (key, reply) in [(k, false), (k.back(), true)] {
            let Some(f) = g.find(now, &key) else { continue };
            if opens && f.closed() { break; } // the same ports again
            // The other side does not open a connection there is (both at once may).
            if opens && reply && f.replied { return none(CT_INVALID); }
            f.last = now;
            f.replied |= reply;
            if i.l4 == TCP {
                if i.tcp_flags & RST != 0 { f.rst = true; }
                else if i.tcp_flags & SYN == 0 {
                    f.rst = false; // the reset did not end it
                    f.est |= f.replied && i.tcp_flags & ACK != 0;
                }
                if i.tcp_flags & FIN != 0 { f.fins |= if reply { 2 } else { 1 }; }
            }
            return Seen { ct: if f.replied { CT_EST } else { CT_NEW }, reply, mark: f.mark, key: Some(key), known: true };
        }
        // Not the first packet of anything (nf_conntrack_proto_tcp): a SYN opens a connection, and a plain segment
        // may belong to one from before the rules.
        if i.l4 == TCP && !matches!(i.tcp_flags & (SYN | ACK | RST | FIN), SYN | ACK) { return none(CT_INVALID); }
        if matches!((i.v6, i.l4, l4.first()), (false, ICMP, Some(0 | 14)) | (true, ICMP6, Some(129))) { return none(CT_INVALID); }
        Seen { ct: CT_NEW, reply: false, mark: 0, key: Some(k), known: false }
    }

    /// The packet was accepted: its flow has this mark from now on, and exists.
    /// False when there is no room for another one.
    fn keep(&self, now: u64, s: &Seen, mark: u32, by: Sid) -> bool {
        let Some(k) = &s.key else { return true };
        let mut g = self.0.lock();
        if s.known { if let Some(f) = g.find(now, k) { f.mark = mark; return true; } }
        // The same ports from the other side, of a connection that is closed.
        let back = k.back();
        for i in g.set(&back) { if g.slots[i].is_some_and(|e| e.0 == back) { g.put(i, None); } }
        let by = g.who(k, by);
        if g.total >= g.full && g.count[by as usize] >= g.each && !g.spare(now, by) { return false; }
        let Some(at) = g.slot(now, k) else { return false };
        g.put(at, Some((*k, Flow { since: now, last: now, replied: false, est: false, rst: false, fins: 0, mark, moved: false, by })));
        true
    }

    #[cfg(test)]
    pub(crate) fn flows(&self) -> usize { self.0.lock().slots.iter().flatten().count() }
    /// The translated flows, and those of the sender that has the most.
    #[cfg(test)]
    pub(crate) fn translated(&self) -> (usize, u16) { let g = self.0.lock(); assert_eq!(g.moved.len(), g.unmoved.len()); (g.moved.len(), g.held.iter().copied().max().unwrap_or(0)) }
    #[cfg(test)]
    pub(crate) fn known(&self, now: u64, p: &[u8]) -> bool { nfpkt::parse(p).is_some_and(|i| self.see(now, &i, p, None).ct == CT_EST) }

    fn first_fragment(&self, now: u64, by: Sid, k: Key, id: u32, ok: bool) {
        let mut g = self.0.lock();
        let i = match g.frags.iter().position(|f| f.0 == by) {
            Some(i) => i,
            // Without memory the later ones are judged for themselves.
            None => { if g.frags.try_reserve(1).is_err() { return; } g.frags.push((by, [None; FRAGS], 0)); g.frags.len() - 1 }
        };
        let (_, v, at) = &mut g.frags[i];
        v[*at] = Some((k, id, now, ok));
        *at = (*at + 1) % FRAGS;
    }

    /// The verdict on the first fragment of the datagram, if it was seen.
    fn fragment(&self, now: u64, by: Sid, k: &Key, id: u32) -> Option<bool> {
        self.0.lock().frags.iter().find(|f| f.0 == by)?.1.iter().flatten().find(|f| f.0 == *k && f.1 == id && now.saturating_sub(f.2) < 30 * SEC).map(|f| f.3)
    }

    /// Give `m`, the packet `i` at `p` from `by`, what is known of its flow, let
    /// `rules` decide about it and keep what follows. `alias`: see `see`.
    pub(crate) fn judge(&self, now: u64, by: Sid, i: &Ip, p: &[u8], alias: Option<Key>, m: &mut Pkt, rules: impl FnOnce(&mut Pkt) -> bool) -> bool {
        let (a, b) = addrs(i.v6, p);
        let whole = Key { v6: i.v6, l4: 0, a, b, ap: 0, bp: 0 };
        let seen = match i.frag {
            Some((id, false)) => {
                if let Some(ok) = self.fragment(now, by, &whole, id) { return ok; }
                Seen { ct: CT_NEW, reply: false, mark: 0, key: None, known: false }
            }
            _ => self.see(now, i, p, alias),
        };
        // As Linux: `nat` chains see the first packet of a flow, and none that belongs to no flow.
        (m.ct, m.reply, m.ctmark, m.tracked) = (seen.ct, seen.reply, seen.mark, seen.known || seen.key.is_none());
        let ok = rules(m) && self.keep(now, &seen, m.ctmark, by);
        if let Some((id, true)) = i.frag { self.first_fragment(now, by, whole, id, ok); }
        ok
    }
}

/// The flows from bridge to bridge. They outlive the rules, as on Linux: a
/// ruleset is often flushed and loaded again.
static BRIDGED: Mutex<Option<Arc<Track>>> = Mutex::new(None);

/// The flows of the stacks of each namespace whose rules needed them.
static TRACKS: Mutex<BTreeMap<u16, Arc<Track>>> = Mutex::new(BTreeMap::new());

pub(crate) fn of(ns: u16) -> Arc<Track> {
    TRACKS.lock().entry(ns).or_insert_with(|| {
        let max = if ns == 0 { MAX_FLOWS_INIT } else { MAX_FLOWS_NS };
        Arc::new(Track::new(max, max as u32 / 2, true))
    }).clone()
}

/// Namespace `ns` is gone.
pub(crate) fn forget(ns: u16) {
    let old = (TRACKS.lock().remove(&ns), if ns == 0 { BRIDGED.lock().take() } else { None });
    drop(old); // outside the locks
}

/// Port `by` is gone, and with it the flows it started.
pub(crate) fn forget_port(by: Sid) {
    let t = BRIDGED.lock().clone();
    if let Some(t) = t {
        let mut g = t.0.lock();
        g.sweep(|_, f| f.by == by);
        g.frags.retain(|f| f.0 != by);
    }
}

/// What becomes of a packet from bridge to bridge.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Way { Drop, Plain, /** With the source postrouting asks for; the flow is the caller's to keep. */ From(Nat) }

/// A packet that came in through bridge port `by` and is to be routed to another bridge:
/// may it pass prerouting, forward and postrouting, and with which source? `m` is as it
/// came in. `can`: the caller can translate its source; otherwise it keeps its own.
pub(crate) fn between(m: &mut Pkt, by: Sid, oif: Ifc, now: u64, can: bool) -> Way {
    let p = m.raw;
    let Some(i) = nfpkt::parse(p) else { return Way::Drop };
    let t = BRIDGED.lock().get_or_insert_with(|| Arc::new(Track::new(MAX_BRIDGED, EACH_BRIDGED, false))).clone();
    let mut from = None;
    let ok = t.judge(now, by, &i, p, None, m, |m| match nfnl::forward(0, m, oif) {
        Some(n @ (Nat::Masq | Nat::Snat(_) | Nat::Snat6(_))) if can => { from = Some(n); false }
        to => to.is_some(),
    });
    match from { Some(n) => Way::From(n), None if ok => Way::Plain, None => Way::Drop }
}

/// The flows of port `by`.
#[cfg(test)]
pub(crate) fn count(by: Sid) -> u32 { BRIDGED.lock().as_ref().map_or(0, |t| t.0.lock().count[by as usize]) }
