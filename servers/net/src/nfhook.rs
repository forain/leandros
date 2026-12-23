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
//! error for its sender, IGMP and MLD reports of the stack do not go through
//! output, and nat chains do not translate here.
//!
//! Locks: called with the stack lock held.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::nfeval::{Ifc, Pkt, EVAL_BUDGET, EVAL_BUDGET_NS, H_IN, H_OUT, H_POST, H_PRE};
use crate::nfnl::{self, NfState};
use crate::nfpkt;
use crate::nftrack::{self, addrs, Track};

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
        if ![H_PRE, H_IN, H_OUT, H_POST].iter().any(|&h| st.acts(h)) { return None; }
        Some(Gate { st, tr: nftrack::of(ns), ns, ifc, own: own(), now, left: POLL_BUDGET_NS })
    }

    fn is_own(&self, v6: bool, a: &[u8; 16]) -> bool {
        if v6 { if a[..15] == [0; 15] && a[15] == 1 { return true; } } else if a[0] == 127 { return true; }
        self.own.iter().any(|o| o.0 == v6 && o.1 == *a)
    }

    /// May the stack have this frame? `via`: the interface it arrived on if that is not the
    /// stack's own, `Ifc::LO` for one that this host sent.
    pub(crate) fn rx(&mut self, f: &[u8], via: Option<Ifc>) -> bool { self.pass(f, true, via) }
    /// May this frame of the stack go out?
    pub(crate) fn tx(&mut self, f: &[u8]) -> bool { self.pass(f, false, Some(Ifc::LO)) }

    #[cfg(test)]
    pub(crate) fn track(&self) -> &Track { &self.tr }

    fn pass(&mut self, f: &[u8], rx: bool, via: Option<Ifc>) -> bool {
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
        let (st, ns, left) = (&self.st, self.ns, &mut self.left);
        self.tr.judge(self.now, rx as u8, &i, p, &mut m, |m| {
            for hook in if rx { [H_PRE, H_IN] } else { [H_OUT, H_POST] } {
                let budget = if ns == 0 { EVAL_BUDGET } else { EVAL_BUDGET_NS.min(*left) };
                let to = (m.dst, m.v6, m.dport, m.local);
                let (ok, _, rest) = nfnl::eval_in(st, hook, m, budget);
                if ns != 0 { *left -= budget - rest; }
                if !ok { return false; }
                // Nothing is translated here.
                (m.dst, m.v6, m.dport, m.local) = to;
            }
            true
        })
    }
}
