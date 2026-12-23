//! The nf_tables rule machine: rules as they are evaluated.
//!
//! `compile` turns the expressions of a rule (netlink attributes, names already
//! resolved) into operations when the rule is added. What it does not know is
//! refused there (EOPNOTSUPP), so no rule is taken that would not do what it
//! says; evaluating parses and allocates nothing. The register file is Linux's:
//! 64 bytes, as four 16-byte or sixteen 4-byte registers.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::nfnl::{attrs, be32, be64, cstr, find, pad4, Chain, Table, MAX_LEVELS};

const EINVAL: i32 = 22;
const EOPNOTSUPP: i32 = 95;

pub const H_PRE: u32 = 0;
pub const H_IN: u32 = 1;
pub const H_FWD: u32 = 2;
pub const H_OUT: u32 = 3;
pub const H_POST: u32 = 4;

/// What one packet may cost at one hook, a unit for each rule and each operation
/// (`LOOKUP_COST` for a set or a jump). The packet is dropped when it is used up.
pub const EVAL_BUDGET: u32 = 1 << 18;
/// The same outside the initial namespace, whose rules any user can load.
pub const EVAL_BUDGET_NS: u32 = 1 << 15;
const LOOKUP_COST: u32 = 8;

const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

/// An interface as rules name it: zero-padded name and index; `NONE` where the hook has none.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Ifc { pub name: [u8; 16], pub idx: u32 }

impl Ifc {
    pub const NONE: Ifc = Ifc { name: [0; 16], idx: 0 };
    pub const LO: Ifc = Ifc { name: *b"lo\0\0\0\0\0\0\0\0\0\0\0\0\0\0", idx: 1 };
    pub fn new(name: &[u8], idx: u32) -> Ifc {
        let mut n = [0u8; 16];
        let l = name.iter().position(|&c| c == 0).unwrap_or(name.len()).min(15);
        n[..l].copy_from_slice(&name[..l]);
        Ifc { name: n, idx }
    }
}

// `ct state` bits (NF_CT_STATE_BIT).
pub const CT_INVALID: u32 = 1;
pub const CT_EST: u32 = 2;
pub const CT_REL: u32 = 4;
pub const CT_NEW: u32 = 8;
pub const CT_UNTRACKED: u32 = 64;

/// `ct state` of a packet of a flow that was (or was not) answered.
pub fn ct_state(answered: bool) -> u32 { if answered { CT_EST } else { CT_NEW } }

/// What the rules see of a packet.
#[derive(Clone, Copy)]
pub struct Pkt<'a> {
    pub l4: u8, pub src: [u8; 4], pub dst: [u8; 4], pub sport: u16, pub dport: u16,
    pub iif: Ifc, pub oif: Ifc,
    pub mark: u32,
    /// The mark of the packet's flow.
    pub ctmark: u32,
    /// `fib daddr type local`.
    pub local: bool,
    /// IPv6 source/destination (a v6 packet: `src`/`dst` unused, family ip6/inet).
    pub v6: Option<([u8; 16], [u8; 16])>,
    /// `ct state`, one of the `CT_*` bits.
    pub ct: u32,
    /// `ct direction`: against the direction of the flow's first packet.
    pub reply: bool,
    /// The packet from its IP header on, for what the fields above do not say;
    /// where they do, they count. Empty when there is no packet (a connect).
    pub raw: &'a [u8],
    /// Offset of the transport header in `raw`; 0: right after an IP header without extensions.
    pub l4off: usize,
    /// A fragment after the first: it has no transport header.
    pub frag: bool,
    /// The TTL or hop limit of `raw` is this much higher than the packet's by now.
    pub aged: u8,
    /// Not the first packet of its flow: its translation is decided, `nat` chains do not see it.
    pub tracked: bool,
    /// Seen before (it waited for a neighbour): counters have counted it.
    pub again: bool,
}

impl Pkt<'_> {
    /// A new IPv4 packet that nothing is known of.
    pub const BLANK: Pkt<'static> = Pkt {
        l4: 0, src: [0; 4], dst: [0; 4], sport: 0, dport: 0, iif: Ifc::NONE, oif: Ifc::NONE, mark: 0, ctmark: 0,
        local: false, v6: None, ct: CT_NEW, reply: false, raw: &[], l4off: 0,
        frag: false, aged: 0, tracked: false, again: false,
    };

    fn net_len(&self) -> usize {
        if self.v6.is_some() { return 40; }
        self.raw.first().map_or(20, |b| (*b & 15) as usize * 4)
    }

    /// Byte `i` of the IP header.
    fn net(&self, i: usize) -> Option<u8> {
        if i >= self.net_len() { return None; }
        if let Some((s, d)) = &self.v6 {
            if (8..24).contains(&i) { return Some(s[i - 8]); }
            if i >= 24 { return Some(d[i - 24]); }
            if self.raw.is_empty() && i == 0 { return Some(0x60); }
            if self.raw.is_empty() && i == 6 { return Some(self.l4); }
        } else {
            if (12..16).contains(&i) { return Some(self.src[i - 12]); }
            if (16..20).contains(&i) { return Some(self.dst[i - 16]); }
            if self.raw.is_empty() && i == 0 { return Some(0x45); }
            if self.raw.is_empty() && i == 9 { return Some(self.l4); }
        }
        let b = self.raw.get(i).copied()?;
        Some(if i == if self.v6.is_some() { 7 } else { 8 } { b.saturating_sub(self.aged) } else { b })
    }

    /// Byte `i` of the transport header.
    fn th(&self, i: usize) -> Option<u8> {
        if self.frag { return None; }
        if matches!(self.l4, PROTO_TCP | PROTO_UDP) && i < 4 {
            return Some(match i { 0 => self.sport >> 8, 1 => self.sport, 2 => self.dport >> 8, _ => self.dport } as u8);
        }
        let o = if self.l4off != 0 { self.l4off } else { self.net_len() };
        self.raw.get(o + i).copied()
    }

    /// `fib daddr type`: RTN_LOCAL, RTN_BROADCAST, RTN_MULTICAST or RTN_UNICAST.
    fn addr_type(&self) -> u32 {
        let multicast = match &self.v6 { Some((_, d)) => d[0] == 0xff, None => self.dst[0] >> 4 == 14 };
        if multicast { 5 } else if self.v6.is_none() && self.dst == [255; 4] { 3 } else if self.local { 2 } else { 1 }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Nat { None, Dnat([u8; 4], u16), Dnat6([u8; 16], u16), Masq, Snat([u8; 4]), Snat6([u8; 16]) }

#[derive(PartialEq, Clone, Copy)]
pub(crate) enum Flow { Fall, Ret, Accept, Drop }

/// Packets and bytes of a `counter`.
pub(crate) type Counter = Arc<(AtomicU64, AtomicU64)>;

/// One operation. `s` and `d` are byte offsets into the registers, checked with
/// their lengths by `compile`.
pub(crate) enum Op {
    Payload { d: u8, net: bool, off: u16, len: u8 },
    Meta { d: u8, key: u8 },
    SetMark(u8),
    Ct { d: u8, key: u8 },
    SetCtMark(u8),
    AddrType(u8),
    Cmp { s: u8, op: u8, v: Box<[u8]> },
    Bits { s: u8, d: u8, mask: Box<[u8]>, xor: Box<[u8]> },
    Range { s: u8, not: bool, from: Box<[u8]>, to: Box<[u8]> },
    Lookup { s: u8, not: bool, set: Box<[u8]> },
    Load { d: u8, v: Box<[u8]> },
    Verdict(Flow),
    Break,
    Jump { to: Box<[u8]>, goto: bool },
    /// `port`: the registers of the lowest and the highest one.
    Dnat { v6: bool, addr: u8, port: Option<(u8, u8)> },
    Snat { v6: bool, addr: u8 },
    Masq,
    Count(Counter),
}

/// An errno and what to say about it.
pub(crate) type Refused = (i32, &'static str);
const BAD: Refused = (EINVAL, "a malformed expression");
fn no(what: &'static str) -> Refused { (EOPNOTSUPP, what) }

/// The byte offset of register `r` when `len` bytes fit from there on.
fn reg(r: Option<u32>, len: usize) -> Result<u8, Refused> {
    let o = match r { Some(r @ 1..=4) => (r as usize - 1) * 16, Some(r @ 8..=23) => (r as usize - 8) * 4, _ => return Err(BAD) };
    if len == 0 || o + pad4(len) > 64 { return Err(BAD); }
    Ok(o as u8)
}

/// A rule's resolved expressions as operations.
pub(crate) fn compile(exprs: &[u8]) -> Result<Vec<Op>, Refused> {
    let mut ops = Vec::new();
    for (_, e) in attrs(exprs) {
        let ea = attrs(e);
        let d = attrs(find(&ea, 2).unwrap_or(&[]));
        let g = |t: u16| find(&d, t).and_then(be32);
        let val = |t: u16| -> Result<Box<[u8]>, Refused> {
            let v = find(&d, t).map(attrs).and_then(|a| find(&a, 1)).ok_or(BAD)?;
            if v.is_empty() || v.len() > 64 { Err(BAD) } else { Ok(v.into()) }
        };
        ops.push(match find(&ea, 1).map(cstr).unwrap_or(b"") {
            b"payload" => {
                if g(5).is_some() { return Err(no("a rule that writes to packets")); } // SREG
                let (base, off, len) = (g(2).ok_or(BAD)?, g(3).ok_or(BAD)?, g(4).ok_or(BAD)? as usize);
                if !matches!(base, 1 | 2) { return Err(no("a match on a link-layer or inner header")); }
                if off > 0xffff { return Err(BAD); }
                Op::Payload { d: reg(g(1), len)?, net: base == 1, off: off as u16, len: len as u8 }
            }
            b"meta" => {
                let key = g(2).ok_or(BAD)?;
                if g(3).is_some() {
                    if key != META_MARK { return Err(no("setting a meta key other than mark")); }
                    Op::SetMark(reg(g(3), 4)?)
                } else {
                    let len = match key {
                        META_LEN | META_MARK | META_IIF | META_OIF => 4,
                        META_PROTOCOL => 2,
                        META_IIFNAME | META_OIFNAME => 16,
                        META_NFPROTO | META_L4PROTO => 1,
                        _ => return Err(no("a match on a meta key other than length, protocol, mark, iif, oif, iifname, oifname, nfproto and l4proto")),
                    };
                    Op::Meta { d: reg(g(1), len)?, key: key as u8 }
                }
            }
            b"ct" => {
                let key = g(2).ok_or(BAD)?;
                if g(4).is_some() {
                    if key != CT_MARK { return Err(no("setting a ct key other than mark")); }
                    Op::SetCtMark(reg(g(4), 4)?)
                } else {
                    let len = match key { CT_STATE | CT_MARK => 4, CT_DIRECTION => 1, _ => return Err(no("a match on a ct key other than state, direction and mark")) };
                    Op::Ct { d: reg(g(1), len)?, key: key as u8 }
                }
            }
            b"fib" => {
                // The address type of the destination; not routes and not the source.
                if g(2) != Some(3) || g(3) != Some(2) { return Err(no("a fib expression other than the type of the destination address")); }
                Op::AddrType(reg(g(1), 4)?)
            }
            b"cmp" => {
                let (v, op) = (val(3)?, g(2).ok_or(BAD)?);
                if op > 5 { return Err(BAD); }
                Op::Cmp { s: reg(g(1), v.len())?, op: op as u8, v }
            }
            b"bitwise" => {
                if g(6).unwrap_or(0) != 0 { return Err(no("a bit shift")); }
                let len = g(3).ok_or(BAD)? as usize;
                let (mask, xor) = (val(4)?, val(5)?);
                if mask.len() != len || xor.len() != len { return Err(BAD); }
                Op::Bits { s: reg(g(1), len)?, d: reg(g(2), len)?, mask, xor }
            }
            b"range" => {
                let (from, to) = (val(3)?, val(4)?);
                if from.len() != to.len() || g(2).unwrap_or(0) > 1 { return Err(BAD); }
                Op::Range { s: reg(g(1), from.len())?, not: g(2) == Some(1), from, to }
            }
            b"lookup" => Op::Lookup {
                s: reg(g(2), 1)?, not: g(5).unwrap_or(0) & 1 != 0, set: find(&d, 1).map(cstr).ok_or(BAD)?.into(),
            },
            b"immediate" => {
                if g(1).ok_or(BAD)? != 0 {
                    let v = val(2)?;
                    Op::Load { d: reg(g(1), v.len())?, v }
                } else {
                    let vd = find(&d, 2).map(attrs).and_then(|a| find(&a, 2)).map(attrs).ok_or(BAD)?;
                    let to = || find(&vd, 2).map(cstr).ok_or(BAD);
                    match find(&vd, 1).and_then(be32).ok_or(BAD)? as i32 {
                        0 => Op::Verdict(Flow::Drop),
                        1 => Op::Verdict(Flow::Accept),
                        -1 => continue, // NFT_CONTINUE
                        -2 => Op::Break,
                        c @ (-3 | -4) => Op::Jump { to: to()?.into(), goto: c == -4 },
                        -5 => Op::Verdict(Flow::Ret),
                        _ => return Err(no("a verdict other than accept, drop, jump, goto, return and continue")),
                    }
                }
            }
            b"nat" => {
                let v6 = match g(2) { Some(10) => true, Some(2) => false, _ => return Err(BAD) };
                if g(3).is_none() { return Err(no("translation of a port alone")); }
                // The other flags only say how to choose among several ports.
                if g(4).is_some_and(|r| Some(r) != g(3)) || g(7).unwrap_or(0) & (NAT_PROTO_OFFSET | NAT_NETMAP) != 0 {
                    return Err(no("translation to a range of addresses or with an offset"));
                }
                let addr = reg(g(3), if v6 { 16 } else { 4 })?;
                match g(1) {
                    Some(0) if g(5).is_some() => return Err(no("source translation to a given port")),
                    Some(0) => Op::Snat { v6, addr },
                    Some(1) => Op::Dnat { v6, addr, port: match g(5) { Some(r) => Some((reg(Some(r), 2)?, reg(g(6).or(Some(r)), 2)?)), None => None } },
                    _ => return Err(BAD),
                }
            }
            b"masq" => {
                if g(2).is_some() || g(3).is_some() { return Err(no("masquerading to given ports")); }
                Op::Masq
            }
            b"counter" => {
                let n = |t: u16| AtomicU64::new(find(&d, t).and_then(be64).unwrap_or(0));
                Op::Count(Arc::new((n(2), n(1))))
            }
            _ => return Err(no("an expression other than payload, meta, ct, fib, cmp, bitwise, range, lookup, immediate, nat, masq and counter")),
        });
    }
    Ok(ops)
}

// NF_NAT_RANGE_*.
const NAT_PROTO_OFFSET: u32 = 32;
const NAT_NETMAP: u32 = 64;

const META_LEN: u32 = 0;
const META_PROTOCOL: u32 = 1;
const META_MARK: u32 = 3;
const META_IIF: u32 = 4;
const META_OIF: u32 = 5;
const META_IIFNAME: u32 = 6;
const META_OIFNAME: u32 = 7;
const META_NFPROTO: u32 = 15;
const META_L4PROTO: u32 = 16;
const CT_STATE: u32 = 0;
const CT_DIRECTION: u32 = 1;
const CT_MARK: u32 = 3;

/// Heap bytes of a rule's operations.
pub(crate) fn ops_bytes(ops: &[Op]) -> usize {
    core::mem::size_of_val(ops) + ops.iter().map(|o| match o {
        Op::Cmp { v, .. } | Op::Load { v, .. } => v.len(),
        Op::Bits { mask, xor, .. } => mask.len() + xor.len(),
        Op::Range { from, to, .. } => from.len() + to.len(),
        Op::Lookup { set, .. } => set.len(),
        Op::Jump { to, .. } => to.len(),
        Op::Count(_) => 32,
        _ => 0,
    }).sum::<usize>()
}

/// Whether evaluating the operations leaves a trace besides the verdict and the packet's own mark.
pub(crate) fn has_effect(ops: &[Op]) -> bool { ops.iter().any(|o| matches!(o, Op::Count(_) | Op::SetCtMark(_))) }

/// `left`: what this packet may still cost.
pub(crate) struct Cx<'a, 'p> { pub t: &'a Table, pub m: &'a mut Pkt<'p>, pub nat: Nat, pub depth: u32, pub left: u32 }

/// Take `n` units of the packet's budget; false when it is used up.
fn charge(cx: &mut Cx, n: u32) -> bool {
    match cx.left.checked_sub(n) { Some(l) => { cx.left = l; true } None => { cx.left = 0; false } }
}

pub(crate) fn run_rules(cx: &mut Cx, c: &Chain) -> Flow {
    for r in &c.rules {
        if !charge(cx, 1) { return Flow::Drop; }
        match run_ops(cx, &r.ops) { Flow::Fall => {} Flow::Ret => return Flow::Fall, f => return f }
    }
    Flow::Fall
}

fn run_chain(cx: &mut Cx, name: &[u8]) -> Flow {
    if cx.depth > MAX_LEVELS { return Flow::Drop; } // not in a committed state
    let t = cx.t;
    let Some(c) = t.chain(name) else { return Flow::Fall };
    cx.depth += 1;
    let f = run_rules(cx, c);
    cx.depth -= 1;
    f
}

/// One rule. `Fall`: on to the next one, because it ended or did not match.
fn run_ops(cx: &mut Cx, ops: &[Op]) -> Flow {
    let mut regs = [0u8; 64];
    // Store `v` at `d`, zero-filled up to a whole register.
    fn set(regs: &mut [u8; 64], d: u8, v: &[u8]) {
        let o = d as usize;
        regs[o..o + v.len()].copy_from_slice(v);
        regs[o + v.len()..o + pad4(v.len())].fill(0);
    }
    fn word(regs: &[u8; 64], s: u8) -> u32 { let o = s as usize; u32::from_ne_bytes([regs[o], regs[o + 1], regs[o + 2], regs[o + 3]]) }
    for op in ops {
        if !charge(cx, if matches!(op, Op::Lookup { .. } | Op::Jump { .. }) { LOOKUP_COST } else { 1 }) { return Flow::Drop; }
        match op {
            Op::Payload { d, net, off, len } => {
                let (mut v, n) = ([0u8; 64], *len as usize);
                for (i, b) in v[..n].iter_mut().enumerate() {
                    let at = *off as usize + i;
                    let Some(x) = (if *net { cx.m.net(at) } else { cx.m.th(at) }) else { return Flow::Fall };
                    *b = x;
                }
                set(&mut regs, *d, &v[..n]);
            }
            Op::Meta { d, key } => {
                let m = &cx.m;
                match *key as u32 {
                    META_LEN => set(&mut regs, *d, &(m.raw.len() as u32).to_ne_bytes()),
                    META_PROTOCOL => set(&mut regs, *d, &(if m.v6.is_some() { 0x86ddu16 } else { 0x0800 }).to_be_bytes()),
                    META_MARK => set(&mut regs, *d, &m.mark.to_ne_bytes()),
                    META_IIF => set(&mut regs, *d, &m.iif.idx.to_ne_bytes()),
                    META_OIF => set(&mut regs, *d, &m.oif.idx.to_ne_bytes()),
                    META_IIFNAME => set(&mut regs, *d, &m.iif.name),
                    META_OIFNAME => set(&mut regs, *d, &m.oif.name),
                    META_NFPROTO => set(&mut regs, *d, &[if m.v6.is_some() { 10 } else { 2 }]),
                    _ => set(&mut regs, *d, &[m.l4]),
                }
            }
            Op::SetMark(s) => cx.m.mark = word(&regs, *s),
            Op::Ct { d, key } => match *key as u32 {
                CT_STATE => set(&mut regs, *d, &cx.m.ct.to_ne_bytes()),
                // As Linux: a packet without a flow has no direction and no mark.
                _ if cx.m.ct & (CT_INVALID | CT_UNTRACKED) != 0 => return Flow::Fall,
                CT_DIRECTION => set(&mut regs, *d, &[cx.m.reply as u8]),
                _ => set(&mut regs, *d, &cx.m.ctmark.to_ne_bytes()),
            },
            Op::SetCtMark(s) => cx.m.ctmark = word(&regs, *s),
            Op::AddrType(d) => set(&mut regs, *d, &cx.m.addr_type().to_ne_bytes()),
            Op::Cmp { s, op, v } => {
                let r = &regs[*s as usize..*s as usize + v.len()];
                let v = &v[..];
                if !match op { 0 => r == v, 1 => r != v, 2 => r < v, 3 => r <= v, 4 => r > v, _ => r >= v } { return Flow::Fall; }
            }
            Op::Bits { s, d, mask, xor } => {
                let (mut v, n) = ([0u8; 64], mask.len());
                for i in 0..n { v[i] = regs[*s as usize + i] & mask[i] ^ xor[i]; }
                set(&mut regs, *d, &v[..n]);
            }
            Op::Range { s, not, from, to } => {
                let r = &regs[*s as usize..*s as usize + from.len()];
                if (r >= &from[..] && r <= &to[..]) == *not { return Flow::Fall; }
            }
            Op::Lookup { s, not, set } => {
                let Some(st) = cx.t.set(set) else { return Flow::Fall };
                if st.hit(&regs, *s as usize) == *not { return Flow::Fall; }
            }
            Op::Load { d, v } => set(&mut regs, *d, v),
            Op::Verdict(f) => return *f,
            Op::Break => return Flow::Fall,
            Op::Jump { to, goto } => return match run_chain(cx, to) {
                // A chain that was gone to does not come back to this one.
                Flow::Fall if *goto => Flow::Ret,
                f => f,
            },
            Op::Dnat { v6, addr, port } => {
                // An inet table mixes targets of both families: one of the other family does not apply.
                if *v6 != cx.m.v6.is_some() { return Flow::Fall; }
                let at = |r: u8| u16::from_be_bytes([regs[r as usize], regs[r as usize + 1]]);
                // As Linux: a port inside the range stays.
                let p = port.map_or(0, |(min, max)| if (at(min)..=at(max)).contains(&cx.m.dport) { cx.m.dport } else { at(min) });
                let a = *addr as usize;
                cx.nat = if *v6 {
                    let mut x = [0u8; 16];
                    x.copy_from_slice(&regs[a..a + 16]);
                    Nat::Dnat6(x, p)
                } else { Nat::Dnat([regs[a], regs[a + 1], regs[a + 2], regs[a + 3]], p) };
                return Flow::Accept;
            }
            Op::Snat { v6, addr } => {
                if *v6 != cx.m.v6.is_some() { return Flow::Fall; }
                let a = *addr as usize;
                cx.nat = if *v6 {
                    let mut x = [0u8; 16];
                    x.copy_from_slice(&regs[a..a + 16]);
                    Nat::Snat6(x)
                } else { Nat::Snat([regs[a], regs[a + 1], regs[a + 2], regs[a + 3]]) };
                return Flow::Accept;
            }
            Op::Masq => { cx.nat = Nat::Masq; return Flow::Accept; }
            Op::Count(_) if cx.m.again => {}
            Op::Count(c) => { c.0.fetch_add(1, Relaxed); c.1.fetch_add(cx.m.raw.len() as u64, Relaxed); }
        }
    }
    Flow::Fall
}
