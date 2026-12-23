//! The nf_tables hooks of a stack: what it receives goes through input (and
//! prerouting), what it sends through output (and postrouting).
//!
//! `poll_stack` makes a [`Gate`] for the poll when the rules of the stack's
//! namespace can drop, count or mark something there; `syngate` hands it every
//! frame between the device and smoltcp. Without such rules nothing here runs.
//! What the initial namespace forwards does not get to a stack: `fwd` takes it
//! through prerouting, forward and postrouting. Other namespaces forward nothing.
//!
//! `ct state` comes from the flow table of the namespace (`nftrack`).
//!
//! Outside, as on Linux: ARP, packet sockets and the DHCPv4 client of the net
//! server (packet sockets there). Unlike Linux, a dropped datagram is not an
//! error for its sender, and IGMP and MLD reports of the stack do not go through
//! output.
//!
//! Translation: outside the initial namespace a destination that prerouting
//! translates to an address of the same interface is rewritten here, and the
//! source of the answers (whole TCP and UDP packets). To any other address the
//! packet would have to be forwarded, which such a namespace does not do: it is
//! dropped. What output translates is decided when a socket connects
//! (`nft_output_dnat`). Masquerading has nothing to change in packets of the
//! stack, which have the address of their interface.
//!
//! Locks: called with the stack lock held.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::nfeval::{Ifc, Nat, Pkt, EVAL_BUDGET, EVAL_BUDGET_NS, H_IN, H_OUT, H_POST, H_PRE};
use crate::nfnl::{self, NfState};
use crate::nfpkt;
use crate::nftrack::{self, addrs, Key, Track};

const UDP: u8 = 17;
/// What the packets of one poll may cost outside the initial namespace; the
/// rest of them are dropped, as if a queue were full.
const POLL_BUDGET_NS: u32 = 1 << 19;

/// The hooks of one stack for one poll.
pub(crate) struct Gate {
    st: Arc<NfState>, tr: Arc<Track>, ns: u16, ifc: Ifc,
    /// Addresses of this host on this stack (IPv4 ones in the first four bytes), and the rest.
    own: Vec<(bool, [u8; 16])>,
    now: u64,
    /// What is left of the poll's budget (not the initial namespace).
    left: u32,
}

impl Gate {
    /// The gate for a stack of `ns` on interface `ifc`; None when no rule there can have an effect.
    pub(crate) fn new(ns: u16, ifc: Ifc, own: impl FnOnce() -> Vec<(bool, [u8; 16])>, now: u64) -> Option<Gate> {
        let st = nfnl::state(ns)?;
        if ![H_PRE, H_IN, H_OUT, H_POST].iter().any(|&h| st.acts(h)) && !(ns != 0 && st.dnats(H_PRE)) { return None; }
        Some(Gate { st, tr: nftrack::of(ns), ns, ifc, own: own(), now, left: POLL_BUDGET_NS })
    }

    fn is_own(&self, v6: bool, a: &[u8; 16]) -> bool {
        if v6 { if a[..15] == [0; 15] && a[15] == 1 { return true; } } else if a[0] == 127 { return true; }
        self.own.iter().any(|o| o.0 == v6 && o.1 == *a)
    }

    /// May the stack have this frame? `via`: the interface it arrived on if that is not the
    /// stack's own, `Ifc::LO` for one that this host sent.
    pub(crate) fn rx(&mut self, f: &mut [u8], via: Option<Ifc>) -> bool { self.pass(f, true, via) }
    /// May this frame of the stack go out? A translated flow's frame is rewritten, in both directions.
    pub(crate) fn tx(&mut self, f: &mut [u8]) -> bool { self.pass(f, false, Some(Ifc::LO)) }

    #[cfg(test)]
    pub(crate) fn track(&self) -> &Track { &self.tr }

    fn pass(&mut self, f: &mut [u8], rx: bool, via: Option<Ifc>) -> bool {
        if f.len() < 14 { return false; }
        let (ty, p) = (u16::from_be_bytes([f[12], f[13]]), &f[14..]);
        if !matches!(ty, 0x0800 | 0x86dd) { return true; }
        // One that does not hold the headers it announces is dropped; a stack would not take it either.
        let Some(i) = nfpkt::parse(p) else { return false };
        if i.v6 != (ty == 0x86dd) { return false; }
        // The net server's own DHCPv4 client on a NIC, a packet socket on Linux.
        if self.ns == 0 && !i.v6 && i.l4 == UDP && i.frag.is_none() && (i.sport, i.dport) == (if rx { (67, 68) } else { (68, 67) }) { return true; }
        let (src, dst) = addrs(i.v6, p);
        let own = (self.is_own(i.v6, &src), self.is_own(i.v6, &dst));
        // What this host sends to itself goes over lo, whichever stack carries it. A frame from outside keeps the interface
        // it arrived on, whatever addresses it names (`rxcheck::from_itself` refuses most of these before).
        let ifc = match via {
            Some(Ifc::LO) if !(own.0 && own.1) => self.ifc,
            Some(v) => v,
            None => self.ifc,
        };
        let Some(mut m) = Pkt::of(p) else { return false };
        if rx { m.iif = ifc; } else { m.oif = ifc; }
        m.local = own.1;
        let key = if self.ns != 0 { Key::of(&i, p) } else { None };
        // The translation of a flow there is, and the one the rules ask for with the first packet of one.
        let known = key.and_then(|k| if rx { self.tr.moved(self.now, &k) } else { self.tr.unmoved(self.now, &k) });
        let mut fresh = None;
        let (st, ns, own_if, left) = (&self.st, self.ns, &self.own, &mut self.left);
        let ok = self.tr.judge(self.now, (rx && !own.0) as u8, &i, p, if rx { None } else { known }, &mut m, |m| {
            for hook in if rx { [H_PRE, H_IN] } else { [H_OUT, H_POST] } {
                let budget = if ns == 0 { EVAL_BUDGET } else { EVAL_BUDGET_NS.min(*left) };
                let to = (m.dst, m.v6, m.dport, m.local);
                let (ok, nat, rest) = nfnl::eval_in(st, hook, m, budget);
                if ns != 0 { *left -= budget - rest; }
                if !ok { return false; }
                if ns != 0 && hook == H_PRE {
                    let there = match nat {
                        Nat::Dnat(a, _) => { let mut w = [0u8; 16]; w[..4].copy_from_slice(&a); Some((w, m.dport)) }
                        Nat::Dnat6(a, _) => Some((a, m.dport)),
                        _ => None,
                    };
                    let Some(k) = key else { if there.is_some() { return false; } continue };
                    if let Some(there) = there {
                        let is_v6 = m.v6.is_some();
                        if !own_if.iter().any(|o| *o == (is_v6, there.0)) { return false; }
                        fresh = Some(k.sent_to(there));
                        m.local = true;
                        continue;
                    }
                    if let (true, Some(t)) = (m.tracked, known) {
                        let (a, port) = t.to();
                        match &mut m.v6 { Some(v) => v.1 = a, None => m.dst.copy_from_slice(&a[..4]) }
                        (m.dport, m.local) = (port, true);
                        continue;
                    }
                }
                // Nothing else is translated here.
                (m.dst, m.v6, m.dport, m.local) = to;
            }
            true
        });
        let tracked = m.tracked;
        if !ok { return false; }
        let (Some(k), l4off, l4, v6) = (key, i.l4off, i.l4, i.v6) else { return true };
        if let Some(t) = fresh {
            if t.to() == k.to() { return true; }
            if !self.tr.move_to(self.now, &k, t) { return false; }
            put(&mut f[14..], v6, l4, l4off, true, t.to());
        } else if let (true, Some(t)) = (tracked, known) {
            put(&mut f[14..], v6, l4, l4off, rx, if rx { t.to() } else { t.from() });
        }
        true
    }
}

/// Give the TCP or UDP packet at `p` another destination (`dst`) or source. The checksums are carried on
/// (RFC 1624), as the payload may be somewhere else.
fn put(p: &mut [u8], v6: bool, l4: u8, l4off: usize, dst: bool, (a, port): ([u8; 16], u16)) {
    fn swap(p: &mut [u8], at: usize, new: &[u8], sum: &mut u32) {
        for (i, n) in new.chunks_exact(2).enumerate() {
            let o = at + 2 * i;
            *sum += !u16::from_be_bytes([p[o], p[o + 1]]) as u32 + u16::from_be_bytes([n[0], n[1]]) as u32;
            p[o..o + 2].copy_from_slice(n);
        }
    }
    fn carry(p: &mut [u8], at: usize, sum: u32) {
        let mut s = !u16::from_be_bytes([p[at], p[at + 1]]) as u32 + sum;
        while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
        p[at..at + 2].copy_from_slice(&(!(s as u16)).to_be_bytes());
    }
    let mut sum = 0;
    let (at, n) = match (v6, dst) { (false, false) => (12, 4), (false, true) => (16, 4), (true, false) => (8, 16), (true, true) => (24, 16) };
    swap(p, at, &a[..n], &mut sum);
    if !v6 { carry(p, 10, sum); }
    swap(p, l4off + 2 * dst as usize, &port.to_be_bytes(), &mut sum);
    let c = l4off + if l4 == UDP { 6 } else { 16 };
    if l4 == UDP && p[c..c + 2] == [0, 0] { return; } // sent without one
    carry(p, c, sum);
    if l4 == UDP && p[c..c + 2] == [0, 0] { p[c..c + 2].fill(0xff); }
}
